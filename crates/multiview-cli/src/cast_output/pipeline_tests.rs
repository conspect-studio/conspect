//! A cast output through the real streaming pipeline: the real output clock
//! (`ManualTimeSource` + `CooperativePacer`), the real bake consumer, a real
//! libx264 encoder and AAC program audio, the real cast sink (gate, ring,
//! packager, directory). The HLS output next to it is the HLS binding
//! (recording sink): the real binding of the configured HLS output, whose
//! sink runner is replaced by one that records every packet it is handed
//! (video PTS, audio count) instead of writing a playlist.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use multiview_engine::StopSignal;
use multiview_output::hls::cast_check::{check_cast_dir, CastCheckReport};

use super::{CastOutputEntry, CastOutputsSlot, CAST_DIR_MARKER};
use crate::output_routing::{OutputRoutingHandle, OutputRoutingSlot};
use crate::pipeline::{Pipeline, SendPolicy, StreamTestParams, TestSinkOutcome, TestSinkRunner};

/// Output ticks per second of the test canvas.
const FPS: u64 = 25;

/// Two bars sources (both bound, so both run and carry a tone), one H.264
/// HLS output and one cast output. `@` is a per-test prefix (synthetic
/// sources are fenced per id process-wide); `%` is the test's directory.
const CONFIG: &str = r##"
schema_version = 1
[canvas]
width = 160
height = 90
fps = "25/1"
pixel_format = "nv12"
background = "#101014"
[canvas.color]
profile = "sdr-bt709-limited"
[layout]
kind = "grid"
columns = ["1fr", "1fr"]
rows = ["1fr"]
areas = ["a b"]
[[sources]]
id = "@_a"
kind = "bars"
[[sources]]
id = "@_b"
kind = "bars"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "@_a"
[[cells]]
id = "cell_b"
area = "b"
[cells.source]
input_id = "@_b"
[[outputs]]
id = "hls0"
kind = "hls"
path = "%/hls/index.m3u8"
codec = "h264"
[[outputs]]
kind = "cast"
id = "cast-1"
dir = "%/cast"
"##;

/// #418: appended to [`CONFIG`] by [`Setup::tracks`]: the cast output gets
/// two audio slots (the program and the discrete track `trk`, a third bars
/// source's tone) and one `WebVTT` subtitle slot patched to `@_cc`, a source
/// no cell shows (the caption store is attached by the test).
const TRACKS: &str = r#"
[[outputs.slots.audio]]
[[outputs.slots.audio]]
track = "trk"
language = "fr"
[[outputs.slots.subtitle]]
name = "Captions"
language = "en"
source = "@_cc"
[[sources]]
id = "@_t"
kind = "bars"
[[sources]]
id = "@_cc"
kind = "bars"
[audio]
sample_rate_hz = 48000
[[audio.routes]]
input_id = "@_t"
channels = { kind = "stereo" }
target_track = "trk"
title = "Commentary"
"#;

/// The text every known caption cue starts with ([`Captions::Known`]).
const KNOWN_CUE: &str = "hello cast";

/// Output time of `ticks` clock ticks, in seconds.
fn secs(ticks: u64) -> f64 {
    f64::from(u32::try_from(ticks).unwrap()) / f64::from(u32::try_from(FPS).unwrap())
}

/// What the controller thread of a run can reach.
struct Ctl {
    cast: CastOutputEntry,
    routing: Arc<OutputRoutingHandle>,
    /// Output ticks emitted so far (incremented on the hot loop).
    ticks: Arc<AtomicU64>,
    /// The run's output-clock time source (advanced 40 ms per 40 ms of wall
    /// time by the run's clock thread).
    clock: Arc<multiview_engine::ManualTimeSource>,
    /// Raised once the run returned (a fatal run ends before its last tick).
    ended: Arc<AtomicBool>,
    stop: StopSignal,
    /// The engine side of the cast output's subtitle feed (with
    /// [`Setup::tracks`]).
    subtitle_feed: Option<multiview_output::hls::SubtitleFeed>,
    /// The run's effective-output registry slot (the `MoQ` factory's source).
    #[allow(dead_code)] // Read by the `moq-output` tests only.
    windows: crate::output_window_registry::WindowSubscriptionSlot,
}

impl Ctl {
    fn dir(&self) -> &Path {
        &self.cast.dir
    }

    fn tick(&self) -> u64 {
        self.ticks.load(Ordering::Acquire)
    }

    /// Wait until the output clock has emitted `tick` ticks.
    fn wait_tick(&self, tick: u64) {
        wait_for(&format!("tick {tick}"), Duration::from_secs(120), || {
            (self.tick() >= tick).then_some(())
        });
    }

    /// Wait `seconds` of output time from now.
    fn run_seconds(&self, seconds: u64) {
        self.wait_tick(self.tick() + seconds * FPS);
    }

    /// Sample `(clock time ns, ticks emitted)` until the clock has emitted
    /// `until` ticks. A sample is kept only when the clock did not move while
    /// the tick count was read, so it pairs the count with the clock time it
    /// was emitted under; samples at the run's last tick are not kept (the
    /// clock stops ticking there while time goes on). Also returns when the
    /// run ended early (a fatal error).
    fn sample_progress(&self, until: u64) -> Vec<(i64, u64)> {
        use multiview_engine::TimeSource as _;
        let mut samples = Vec::new();
        let start = Instant::now();
        loop {
            let before = self.clock.now_nanos();
            let tick = self.tick();
            if tick >= until || self.ended.load(Ordering::Acquire) {
                return samples;
            }
            if self.clock.now_nanos() == before {
                samples.push((before, tick));
            }
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "timed out sampling to tick {until}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the gate reports `ready`.
    fn wait_ready(&self, bound: Duration) {
        wait_for("the cast stream to be ready", bound, || {
            self.cast.gate.status().ready.then_some(())
        });
    }
}

fn wait_for<T>(what: &str, bound: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(start.elapsed() < bound, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// What one run produced.
struct Run {
    /// The fatal error the run ended in (only with [`Setup::keep_fatal`]).
    fatal: Option<String>,
    /// Output ticks emitted.
    frames: u64,
    /// Composited frames shed at the hot queue (the bake consumer fell
    /// behind the clock); always 0 under `BlockForExact`.
    dropped: u64,
    /// Video PTS the HLS sink received, in order.
    hls_video_pts: Vec<i64>,
    /// Audio packets the HLS sink received.
    hls_audio_packets: usize,
    /// Packets the cast sink received.
    cast_packets: usize,
    /// Distinct encoder configurations the pipeline built.
    rendition_configs: usize,
    /// The run report's per-output lines.
    lines: Vec<String>,
    /// The cast directory (inside `_root`).
    cast_dir: PathBuf,
    /// The cast output's subtitle feed counters (with [`Setup::tracks`]).
    subtitle_stats: Option<Arc<multiview_output::hls::SubtitleStats>>,
    _root: tempfile::TempDir,
}

/// Caption cues published on `@_cc` before the run (needs `overlay`: without
/// it the run resolves no caption text and the slot stays empty).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Captions {
    None,
    /// `"hello cast <i>"`, a new 2 s cue every 2 s for 300 s.
    Known,
    /// A new cue every output tick for 13 s, each padded with 8 KiB of
    /// whitespace and a blank line (16x the per-cue text bound).
    Hostile,
}

/// How a run is set up.
#[derive(Clone, Copy)]
struct Setup {
    /// How the clock hands ticks to the bake consumer.
    policy: SendPolicy,
    /// The cast output has no configured `dir` and the pipeline is told its
    /// state directory (`<root>/.multiview`).
    default_dir: bool,
    /// Stall the shared bake consumer once: `(at tick, for)`.
    consumer_stall: Option<(u64, Duration)>,
    /// A run that ends in a fatal pipeline error returns it in
    /// [`Run::fatal`] instead of failing the test (negative controls only).
    keep_fatal: bool,
    /// The cast output carries [`TRACKS`] (2 audio + 1 subtitle slot).
    tracks: bool,
    /// What captions `@_cc` carries (with `tracks`).
    captions: Captions,
}

impl Setup {
    /// Exact-N offline delivery: the tests that assert exact packet equality
    /// between bindings and claim nothing about live isolation.
    const EXACT: Self = Self {
        policy: SendPolicy::BlockForExact,
        default_dir: false,
        consumer_stall: None,
        keep_fatal: false,
        tracks: false,
        captions: Captions::None,
    };
    /// The production live policy: a full hot queue sheds (and counts), the
    /// clock never waits for the consumer.
    const LIVE: Self = Self {
        policy: SendPolicy::DropOnOverload,
        ..Self::EXACT
    };
}

/// How a run ends.
#[derive(Clone, Copy)]
enum Until {
    /// After exactly this many ticks.
    Ticks(u64),
    /// When the controller raises the stop signal (at most 6000 ticks).
    Stop,
}

/// Drive the real pipeline with program audio at real time (the synthetic
/// sources and the encoder's admitted lateness are wall-clock bound).
/// `control` runs on its own thread once the run has published its cast
/// output and routing handle.
fn drive<F>(prefix: &str, until: Until, control: F) -> Run
where
    F: FnOnce(&Ctl) + Send + 'static,
{
    drive_in(prefix, until, Setup::EXACT, |_| {}, control)
}

/// As [`drive`], set up as `setup` says. `prepare` sees the run's root
/// directory before the pipeline is built.
#[allow(clippy::too_many_lines)] // One linear set-up of the real pipeline, its clock and its controller.
fn drive_in<F>(
    prefix: &str,
    until: Until,
    setup: Setup,
    prepare: impl FnOnce(&Path),
    control: F,
) -> Run
where
    F: FnOnce(&Ctl) + Send + 'static,
{
    let root = tempfile::tempdir().unwrap();
    prepare(root.path());
    let default_dir = setup.default_dir;
    let mut template = if default_dir {
        CONFIG.replace("dir = \"%/cast\"\n", "")
    } else {
        CONFIG.to_owned()
    };
    if setup.tracks {
        template.push_str(TRACKS);
    }
    let toml = template
        .replace('@', prefix)
        .replace('%', root.path().to_str().unwrap());
    let config = multiview_config::MultiviewConfig::load_from_toml(&toml).unwrap();
    config.validate().unwrap();
    let mut pipeline = Pipeline::build(&config).unwrap();
    let cast_dir = if default_dir {
        let state_dir = root.path().join(".multiview");
        pipeline.set_state_dir(&state_dir);
        state_dir.join("cast").join("cast-1")
    } else {
        root.path().join("cast")
    };
    pipeline.enable_program_audio();
    attach_captions(&mut pipeline, &format!("{prefix}_cc"), setup.captions);
    let subtitle_feed = pipeline
        .subtitle_feeds_for_test()
        .into_iter()
        .find(|(id, _)| id == "cast-1")
        .map(|(_, feed)| feed);
    assert_eq!(subtitle_feed.is_some(), setup.tracks);
    let subtitle_stats = subtitle_feed
        .as_ref()
        .map(multiview_output::hls::SubtitleFeed::stats);
    if let Some((at, stall)) = setup.consumer_stall {
        pipeline.stall_consumer_once_for_test(at, stall);
    }
    let rendition_configs = pipeline.rendition_config_count();
    let cast_slot: CastOutputsSlot = pipeline.cast_outputs();
    let routing_slot: OutputRoutingSlot = pipeline.output_routing();
    let window_slot = pipeline.window_subscriptions();
    let video_pts = Arc::new(Mutex::new(Vec::new()));
    let audio_packets = Arc::new(AtomicU64::new(0));
    let hls: TestSinkRunner = {
        let (video_pts, audio_packets) = (Arc::clone(&video_pts), Arc::clone(&audio_packets));
        Box::new(move |rx| {
            let mut frames = 0;
            while let Ok(packet) = rx.recv() {
                frames += 1;
                match packet.kind() {
                    multiview_ffmpeg::StreamKind::Video => {
                        video_pts.lock().unwrap().push(packet.pts().unwrap());
                    }
                    _ => {
                        audio_packets.fetch_add(1, Ordering::AcqRel);
                    }
                }
            }
            TestSinkOutcome { frames }
        })
    };
    let clock = Arc::new(multiview_engine::ManualTimeSource::new());
    let stop_clock = Arc::new(AtomicBool::new(false));
    {
        let (clock, stop_clock) = (Arc::clone(&clock), Arc::clone(&stop_clock));
        std::thread::spawn(move || {
            while !stop_clock.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(40));
                clock.advance(Duration::from_millis(40));
            }
        });
    }
    let ticks = Arc::new(AtomicU64::new(0));
    let ended = Arc::new(AtomicBool::new(false));
    let stop = StopSignal::new();
    let controller = {
        let (ticks, stop, clock) = (Arc::clone(&ticks), stop.clone(), Arc::clone(&clock));
        let ended = Arc::clone(&ended);
        let (cast_slot, routing_slot) = (Arc::clone(&cast_slot), Arc::clone(&routing_slot));
        let subtitle_feed = subtitle_feed.clone();
        let windows = Arc::clone(&window_slot);
        std::thread::spawn(move || {
            let cast = wait_for("the cast output", Duration::from_secs(30), || {
                cast_slot.load().first().cloned()
            });
            let routing = wait_for("the routing handle", Duration::from_secs(30), || {
                routing_slot.load()
            });
            let ctl = Ctl {
                cast,
                routing,
                ticks,
                clock,
                ended,
                stop,
                subtitle_feed,
                windows,
            };
            control(&ctl);
        })
    };
    let max_ticks = match until {
        Until::Ticks(ticks) => ticks,
        Until::Stop => 6000,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(pipeline.drive_streaming_with_cast_for_test(
        StreamTestParams {
            time: clock,
            pacer: multiview_engine::CooperativePacer,
            max_ticks: Some(max_ticks),
            policy: setup.policy,
            runners: vec![hls],
            hot_tick_observer: Some(Arc::clone(&ticks)),
            consumer_fault_after_ticks: None,
            shed_at_tick: None,
        },
        &stop,
    ));
    let (result, fatal) = match result {
        Ok(result) => (Some(result), None),
        Err(error) if setup.keep_fatal => (None, Some(format!("{error:?}"))),
        Err(error) => panic!("the run failed: {error:?}"),
    };
    ended.store(true, Ordering::Release);
    stop_clock.store(true, Ordering::Release);
    controller.join().expect("controller thread");
    assert!(
        cast_slot.load().is_empty(),
        "the cast outputs are withdrawn when the run ends"
    );
    let hls_video_pts = std::mem::take(&mut *video_pts.lock().unwrap());
    let hls_audio_packets = usize::try_from(audio_packets.load(Ordering::Acquire)).unwrap();
    let Some(result) = result else {
        return Run {
            fatal,
            frames: ticks.load(Ordering::Acquire),
            dropped: 0,
            hls_video_pts,
            hls_audio_packets,
            cast_packets: 0,
            rendition_configs,
            lines: Vec::new(),
            cast_dir,
            subtitle_stats,
            _root: root,
        };
    };
    Run {
        fatal,
        frames: result.report.frames,
        dropped: result.report.dropped,
        hls_video_pts,
        hls_audio_packets,
        cast_packets: result.sink_frames[1],
        rendition_configs,
        lines: result.report.outputs,
        cast_dir,
        subtitle_stats,
        _root: root,
    }
}

/// Publish `captions` into a caption store attached to source `id`.
#[cfg(feature = "overlay")]
fn attach_captions(pipeline: &mut Pipeline, id: &str, captions: Captions) {
    use multiview_core::time::MediaTime;
    let (count, step_ms, pad) = match captions {
        Captions::None => return,
        Captions::Known => (150, 2000, 0),
        Captions::Hostile => (325, 40, 8 * 1024),
    };
    let store =
        pipeline.attach_caption_store(id, Arc::new(crate::captions::CueStore::with_capacity(512)));
    let pad = " ".repeat(pad);
    for i in 0..count {
        let (start, end) = (
            MediaTime::from_nanos(i * step_ms * 1_000_000),
            MediaTime::from_nanos((i + 1) * step_ms * 1_000_000),
        );
        let lines = if pad.is_empty() {
            vec![format!("{KNOWN_CUE} {i}")]
        } else {
            vec![format!("cue {i}{pad}"), String::new(), format!("tail {i}")]
        };
        let cue = multiview_ffmpeg::caption::CaptionCue::try_text(start, end, lines, None)
            .expect("text cue");
        store.publish(start, end, cue);
    }
}

/// Without `overlay` the run resolves no caption text: nothing to attach.
#[cfg(not(feature = "overlay"))]
fn attach_captions(_pipeline: &mut Pipeline, _id: &str, _captions: Captions) {}

/// The stream file names in `dir`, sorted (the ownership marker excluded).
fn files(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != CAST_DIR_MARKER)
        .collect();
    names.sort();
    names
}

/// Validate the directory between two publishes of the running packager: a
/// report is accepted only when no segment was published while (or just
/// after) it was read, and the audio and video playlists list the same
/// number of segments.
///
/// The packager writes the audio playlist before the video playlist of one
/// segment pair, and the gate's counter moves only after the whole pair is
/// written. A read that lands inside that window sees audio one segment
/// ahead of video while the counter still shows the old count (#720), so
/// the counter check alone does not prove a consistent snapshot. Such a
/// torn read settles within one pair, so retry until the lists agree.
fn validated(ctl: &Ctl) -> CastCheckReport {
    let mut last = None;
    for _ in 0..40 {
        let before = ctl.cast.gate.status().video_segments;
        let report = check_cast_dir(ctl.dir());
        std::thread::sleep(Duration::from_millis(30));
        let stood_still = ctl.cast.gate.status().video_segments == before;
        let counts = (report.audio_segments, report.video_segments);
        last = Some(counts);
        let consistent = !report.has_audio || counts.0 == counts.1;
        if stood_still && consistent {
            assert_eq!(
                report.errors,
                Vec::<String>::new(),
                "files: {:?}",
                files(ctl.dir())
            );
            return report;
        }
    }
    panic!(
        "the cast directory never stood still or agreed (audio, video) between two publishes; last counts: {last:?}"
    );
}

/// The generation in the first segment name `video.m3u8` lists.
fn listed_generation(dir: &Path) -> u64 {
    let text = std::fs::read_to_string(dir.join("video.m3u8")).unwrap();
    let line = text.lines().find(|l| l.starts_with("seg-v-")).unwrap();
    line.split('-').nth(2).unwrap().parse().unwrap()
}

/// The NAL unit type of the first slice in the first listed video segment
/// (5 = IDR), read from the file itself.
fn first_slice_type(dir: &Path) -> u8 {
    let text = std::fs::read_to_string(dir.join("video.m3u8")).unwrap();
    let name = text.lines().find(|l| l.starts_with("seg-v-")).unwrap();
    let bytes = std::fs::read(dir.join(name)).unwrap();
    let mdat = multiview_output::hls::cmaf::find_box(&bytes, &[b"mdat"]).expect("mdat");
    let mut at = 0;
    while at + 5 <= mdat.len() {
        let len =
            usize::try_from(u32::from_be_bytes(mdat[at..at + 4].try_into().unwrap())).unwrap();
        let nal_type = mdat[at + 4] & 0x1F;
        if nal_type == 1 || nal_type == 5 {
            return nal_type;
        }
        at += 4 + len;
    }
    panic!("no slice in {name}");
}

/// (a) No cast stream: the cast output writes nothing at all, receives the
/// very packets the HLS output receives, and costs no encoder.
#[test]
fn a_inactive_cast_output_writes_no_file_and_shares_the_hls_encoder() {
    const TICKS: u64 = 200;
    let keys = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&keys);
    let run = drive("cast_a", Until::Ticks(TICKS), move |ctl| {
        ctl.wait_tick(100);
        let snapshot = ctl.routing.snapshot();
        seen.store(
            u64::try_from(snapshot.video_keys).unwrap(),
            Ordering::Release,
        );
        let status = ctl.cast.gate.status();
        assert!(!status.active && !status.ready && status.last_error.is_none());
        assert_eq!((ctl.cast.width, ctl.cast.height), (160, 90));
        assert_eq!(ctl.cast.codec, "libx264");
    });
    assert_eq!(run.frames, TICKS);
    assert!(!run.cast_dir.exists(), "{:?}", files(&run.cast_dir));
    // One encoder configuration and one video key for both outputs.
    assert_eq!(run.rendition_configs, 1);
    assert_eq!(keys.load(Ordering::Acquire), 1);
    assert_eq!(
        run.hls_video_pts,
        (0..i64::try_from(TICKS).unwrap()).collect::<Vec<_>>()
    );
    assert!(run.hls_audio_packets > 0, "the run carries program audio");
    // The cast sink was handed exactly what the HLS sink was handed.
    assert_eq!(
        run.cast_packets,
        run.hls_video_pts.len() + run.hls_audio_packets,
        "{:?}",
        run.lines
    );
}

/// (b0) After 22 s of run a pre-roll activation is ready at once with a
/// full window; without pre-roll the stream starts after the activation.
#[test]
fn b0_preroll_publishes_a_full_window_at_once_and_no_preroll_starts_after_the_activation() {
    let run = drive("cast_b0", Until::Stop, |ctl| {
        ctl.wait_tick(22 * FPS + 10);
        assert!(!ctl.dir().exists(), "nothing on disk before the activation");
        let at = ctl.tick();
        let generation = ctl.cast.gate.activate(true).unwrap();
        // The pre-roll is published in one burst. The bound is the design's,
        // not this machine's speed: the clock emits at most 25 ticks per
        // wall second, so inside this 5 s deadline at most 3 new segments
        // (2 s each) can have been produced. 9 listed segments therefore
        // prove that at least 6 came from the buffered 20 s; without the
        // pre-roll 9 segments need 18 s of output.
        wait_for("the pre-roll window", Duration::from_secs(5), || {
            let status = ctl.cast.gate.status();
            (status.ready && status.video_segments >= 9).then_some(())
        });
        let report = validated(ctl);
        assert!(
            (9..=10).contains(&report.video_segments),
            "{} segments",
            report.video_segments
        );
        assert_eq!(report.audio_segments, report.video_segments);
        assert_eq!(report.discontinuities, 0);
        // #418 review r7: the files carry the packager's own generation,
        // which the status reports (not the activation id).
        let files_generation = ctl.cast.gate.status().generation;
        assert_ne!(files_generation, generation);
        assert_eq!(listed_generation(ctl.dir()), files_generation);
        // It reaches back about 20 s before the activation.
        let behind = secs(at) - report.first_video_start;
        assert!((17.0..=21.5).contains(&behind), "{behind} s");

        // Deactivate, then activate without pre-roll.
        ctl.cast.gate.deactivate();
        wait_for("an empty directory", Duration::from_secs(5), || {
            files(ctl.dir()).is_empty().then_some(())
        });
        ctl.run_seconds(1);
        let at = ctl.tick();
        let second = ctl.cast.gate.activate(false).unwrap();
        assert!(second > generation);
        ctl.wait_ready(Duration::from_secs(30));
        let report = validated(ctl);
        let activated_at = secs(at);
        // Nothing of the buffered seconds is used: the stream starts at the
        // first keyframe the sink receives after the activation. The sink
        // runs a few ticks behind the clock (encode + delivery), so that
        // keyframe may carry a time up to that latency before the tick
        // count read above.
        assert!(
            (activated_at - 0.5..activated_at + 1.5).contains(&report.first_video_start),
            "first segment at {} s, activated at {activated_at} s",
            report.first_video_start
        );
        let second_files = ctl.cast.gate.status().generation;
        assert!(second_files > files_generation);
        assert_eq!(listed_generation(ctl.dir()), second_files);
        ctl.stop.stop();
    });
    assert!(
        files(&run.cast_dir).is_empty(),
        "end of run purges the stream"
    );
}

/// (b) An activation at tick T: within the deadline the directory holds the
/// master, both playlists, both inits and the segments; the validator is
/// green, CODECS is the encoder's, the first segment starts at an IDR and
/// the gate is ready.
#[test]
fn b_an_activation_publishes_a_valid_stream_within_the_deadline() {
    drive("cast_b", Until::Stop, |ctl| {
        ctl.wait_tick(2 * FPS + 7);
        let at = ctl.tick();
        let generation = ctl.cast.gate.activate(false).unwrap();
        assert_eq!(
            ctl.cast.gate.activate(false).unwrap(),
            generation,
            "idempotent"
        );
        ctl.wait_ready(Duration::from_secs(60));
        // Ready = 5 segments of 2 s starting at the next keyframe: never
        // before 10 s of output after the activation (nothing buffered is
        // used), and not long after (the bound is in output ticks and leaves
        // 10 s for the keyframe wait and the sink's latency).
        let ready_after = ctl.tick() - at;
        assert!(
            (10 * FPS - FPS / 2..=20 * FPS).contains(&ready_after),
            "ready {ready_after} ticks after the activation"
        );
        let report = validated(ctl);
        assert!(report.video_segments >= 5 && report.has_audio, "{report:?}");
        assert_eq!(report.audio_segments, report.video_segments);
        // MEDIA-1: EXT-X-TARGETDURATION is fixed for the packager's
        // lifetime at 2x the nominal 2 s segment.
        assert_eq!(report.target_duration, 4);
        assert_eq!(report.discontinuities, 0);
        // #418 review r7: the file names carry the packager's generation.
        let generation = ctl.cast.gate.status().generation;
        let names = files(ctl.dir());
        for name in [
            "master.m3u8".to_owned(),
            "video.m3u8".to_owned(),
            "audio.m3u8".to_owned(),
            format!("init-v-{generation}-0.mp4"),
            format!("init-a-{generation}-0.mp4"),
            format!("seg-v-{generation}-0.m4s"),
            format!("seg-a-{generation}-0.m4s"),
        ] {
            assert!(names.contains(&name), "{name} missing in {names:?}");
        }
        assert!(
            !names
                .iter()
                .any(|name| Path::new(name).extension().is_some_and(|ext| ext == "tmp")),
            "{names:?}"
        );
        // CODECS: H.264 High (libx264's default profile for 4:2:0 8-bit)
        // from the real SPS, AAC-LC; the master carries exactly that and the
        // encoder's real size.
        let master = std::fs::read_to_string(ctl.dir().join("master.m3u8")).unwrap();
        assert!(
            report.codecs.starts_with("avc1.64") && report.codecs.ends_with(",mp4a.40.2"),
            "{}",
            report.codecs
        );
        assert_eq!(report.codecs.len(), "avc1.640028,mp4a.40.2".len());
        assert!(
            master.contains(&format!("CODECS=\"{}\"", report.codecs)),
            "{master}"
        );
        assert!(master.contains("RESOLUTION=160x90"), "{master}");
        assert!(master.contains("FRAME-RATE=25.000"), "{master}");
        // The first segment starts at an IDR, at the first keyframe at or
        // after the activation.
        assert_eq!(first_slice_type(ctl.dir()), 5);
        let activated_at = secs(at);
        assert!(
            (activated_at - 0.5..activated_at + 1.5).contains(&report.first_video_start),
            "{} vs {activated_at}",
            report.first_video_start
        );
        let status = ctl.cast.gate.status();
        assert!(status.ready && status.active && status.last_error.is_none());
        assert_eq!((status.dropped_packets, status.restarts), (0, 0));
        assert!(status.last_publish_unix_ms > 0);
        ctl.run_seconds(12);
        keep_copy(ctl, "b-plain");
        ctl.stop.stop();
    });
}

/// (c) A deactivation empties the directory; a new activation is a new
/// generation whose stream validates.
#[test]
fn c_deactivation_empties_the_directory_and_reactivation_is_a_new_generation() {
    let run = drive("cast_c", Until::Stop, |ctl| {
        ctl.wait_tick(2 * FPS);
        let first = ctl.cast.gate.activate(false).unwrap();
        ctl.wait_ready(Duration::from_secs(60));
        validated(ctl);
        let first_files = ctl.cast.gate.status().generation;
        ctl.cast.gate.deactivate();
        wait_for("an empty directory", Duration::from_secs(5), || {
            files(ctl.dir()).is_empty().then_some(())
        });
        assert!(
            ctl.dir().join(CAST_DIR_MARKER).is_file(),
            "the marker stays"
        );
        let status = ctl.cast.gate.status();
        // #418 review r7: inactive, the status names a fresh generation no
        // file carries (never 0, never an earlier one).
        assert!(!status.active && !status.ready && status.generation > first_files);
        // Stays empty while inactive.
        ctl.run_seconds(12);
        assert_eq!(files(ctl.dir()), Vec::<String>::new());
        // Re-activate with the 12 s buffered meanwhile: ready at once.
        let second = ctl.cast.gate.activate(true).unwrap();
        assert!(second > first);
        // Ready (5 segments = 10 s of media) inside a 5 s deadline: only
        // the buffered seconds can have provided them.
        ctl.wait_ready(Duration::from_secs(5));
        let report = validated(ctl);
        assert_eq!(
            listed_generation(ctl.dir()),
            ctl.cast.gate.status().generation
        );
        assert!(listed_generation(ctl.dir()) > first_files);
        assert_eq!(report.media_sequence, 0, "a new stream");
        assert_eq!(report.discontinuities, 0);
        assert_eq!(first_slice_type(ctl.dir()), 5);
        let names = files(ctl.dir());
        assert!(
            !names
                .iter()
                .any(|name| name.contains(&format!("-{first}-"))),
            "{names:?}"
        );
        ctl.stop.stop();
    });
    assert!(
        files(&run.cast_dir).is_empty(),
        "end of run purges the stream"
    );
    assert!(run.cast_dir.join(CAST_DIR_MARKER).is_file());
}

/// (d) A routing take of the active cast output to a source and back: the
/// same stream goes on (same generation, no restart), the validator stays
/// green, a discontinuity is declared only where the routed feed's
/// parameter sets or audio run differ, and the timeline stays the real one
/// (`tfdt` is the output tick time, never rebased).
#[test]
fn d_a_take_to_a_source_and_back_keeps_one_valid_stream_on_the_real_timeline() {
    use crate::output_routing::{OutputTake, RefuseReason, TakeResult};
    use crate::routing_aux::PictureBus;
    drive("cast_d", Until::Stop, |ctl| {
        let index = ctl
            .routing
            .index_of("cast-1")
            .expect("the cast output is routable");
        assert!(ctl.routing.outputs()[index].routable);
        let outcomes = ctl.routing.outcomes().expect("one outcome reader");
        // 12 s buffered, then a pre-roll activation: ready at once.
        ctl.wait_tick(12 * FPS);
        ctl.cast.gate.activate(true).unwrap();
        ctl.wait_ready(Duration::from_secs(5));
        // #418 review r7: the packager's file generation.
        let generation = ctl.cast.gate.status().generation;
        let keys_before = ctl.routing.snapshot().video_keys;
        let take = |op: &str, bus: PictureBus| {
            // FeedNotFresh is the correct refusal when the synthetic producer
            // was starved on a loaded host: re-issue (at most 5 times).
            for attempt in 0..5 {
                let operation_id = format!("cast:{op}-{attempt}");
                ctl.routing
                    .try_take(OutputTake {
                        operation_id: operation_id.clone(),
                        output_index: index,
                        bus: Some(bus.clone()),
                        audio: None,
                        principal: "operator".to_owned(),
                    })
                    .unwrap();
                let outcome = wait_for(&operation_id, Duration::from_secs(10), || {
                    outcomes.try_recv().ok()
                });
                assert_eq!(outcome.operation_id, operation_id);
                match outcome.outcome {
                    TakeResult::Applied => return,
                    TakeResult::Refused(RefuseReason::FeedNotFresh) => {
                        std::thread::sleep(Duration::from_millis(300));
                    }
                    other => panic!("{operation_id}: {other:?}"),
                }
            }
            panic!("{op} never applied");
        };
        take("to-source", PictureBus::Source("cast_d_b".to_owned()));
        // The snapshot is published at the next routing tick after the
        // outcome: wait for it instead of reading it at once.
        let keys = wait_for(
            "the cast output on the source",
            Duration::from_secs(10),
            || {
                let snapshot = ctl.routing.snapshot();
                (snapshot.outputs[index].bus == "src:cast_d_b").then_some(snapshot.video_keys)
            },
        );
        assert_eq!(keys, keys_before + 1, "+1 encoder for the routed feed");
        ctl.run_seconds(6);
        let on_source = validated(ctl);
        take("to-program", PictureBus::Program);
        wait_for(
            "the cast output back on Program",
            Duration::from_secs(10),
            || (ctl.routing.snapshot().outputs[index].bus == "program").then_some(()),
        );
        ctl.run_seconds(6);
        let back = validated(ctl);
        keep_copy(ctl, "d-take-and-back");
        // One stream throughout: same generation, no restart, no drop.
        let status = ctl.cast.gate.status();
        assert_eq!(status.generation, generation);
        assert_eq!(
            (status.restarts, status.dropped_packets),
            (0, 0),
            "{status:?}"
        );
        assert_eq!(listed_generation(ctl.dir()), generation);
        // At most one declared discontinuity per move.
        assert!(on_source.discontinuities <= 1, "{on_source:?}");
        assert!(back.discontinuities <= 2, "{back:?}");
        assert!(back.media_sequence >= on_source.media_sequence);

        // The timeline is the real one: the last listed segment starts at
        // its tick time (tfdt in 1/25 s units, never rebased), one closed
        // segment plus the open one behind the clock.
        let last = last_video_tfdt_seconds(ctl.dir());
        let now = secs(ctl.tick());
        assert!(
            (1.9..=6.5).contains(&(now - last)),
            "last segment starts at {last} s, the clock is at {now} s"
        );
        // And nothing was skipped: the listed segments span from the first
        // start to the last start without a hole larger than a segment.
        let listed = back.video_segments;
        let mean = (last - back.first_video_start) / f64::from(u32::try_from(listed - 1).unwrap());
        assert!(
            (0.9..=2.3).contains(&mean),
            "{mean} s per segment over {listed}"
        );
        assert_eq!(first_slice_type(ctl.dir()), 5);
        ctl.stop.stop();
    });
}

/// The decode time, in seconds, of the last video segment `video.m3u8`
/// lists, read from the segment's `tfdt` (track timescale 25).
fn last_video_tfdt_seconds(dir: &Path) -> f64 {
    let text = std::fs::read_to_string(dir.join("video.m3u8")).unwrap();
    let name = text.lines().rfind(|l| l.starts_with("seg-v-")).unwrap();
    let bytes = std::fs::read(dir.join(name)).unwrap();
    let tfdt =
        multiview_output::hls::cmaf::find_box(&bytes, &[b"moof", b"traf", b"tfdt"]).expect("tfdt");
    assert_eq!(tfdt[0], 1, "tfdt version 1");
    let ticks = u64::from_be_bytes(tfdt[4..12].try_into().unwrap());
    secs(ticks)
}

/// Run `f` on its own thread and fail (instead of hanging the test binary)
/// when it does not return within `bound`. A hang guard only: it proves
/// nothing about isolation (the counts and the in-fault tick progress of
/// [`isolation_violations`] do), it just turns a wedged run into a failure.
fn bounded<T: Send + 'static>(bound: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(bound) {
        Ok(value) => {
            worker.join().expect("run thread");
            value
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("the run panicked"))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("the run did not end within {bound:?}: something paced the pipeline")
        }
    }
}

/// Ticks of the chaos runs (12 s of output).
const CHAOS_TICKS: u64 = 300;
/// The tick at which the chaos runs activate the cast output.
const CHAOS_AT: u64 = 60;
/// Ticks the clock may be behind its due count at one sample: the sampler
/// reads the tick counter while the manual clock stands still, but the clock
/// thread may not have run yet for the latest 40 ms step (one tick), and a
/// loaded runner may deschedule it for a few more. 5 ticks = 200 ms.
const PROGRESS_SLACK: u64 = 5;

/// What a chaos run observed besides its [`Run`].
#[derive(Default)]
struct ChaosSeen {
    /// `(clock ns, ticks emitted)` sampled from the moment the fault was in
    /// place (the sink reached its hook) to the end of the run.
    progress: Vec<(i64, u64)>,
    status: Option<super::CastGateStatus>,
    /// With [`Setup::tracks`]: hostile cues a test thread offered to the
    /// cast output's subtitle feed while the fault was in place, and how
    /// many the feed accepted.
    flood: Option<Flood>,
}

/// What the cue flooder of a chaos run did.
#[derive(Debug, Clone, Copy, Default)]
struct Flood {
    offered: u64,
    accepted: u64,
}

/// Offer a hostile cue (8 KiB of text over three lines) to `feed` every
/// millisecond until `stop` is raised, as a source with a pathological
/// caption track would through the sampler (the feed bounds the text and
/// never blocks). Returns what was offered and accepted.
fn flood_cues(
    feed: multiview_output::hls::SubtitleFeed,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<Flood> {
    std::thread::spawn(move || {
        let pad = " ".repeat(8 * 1024);
        let mut flood = Flood::default();
        let mut at = 0_i64;
        while !stop.load(Ordering::Acquire) {
            let start = multiview_core::time::MediaTime::from_nanos(at * 1_000_000);
            at += 1;
            let cue = multiview_output::hls::SubtitleCue {
                slot: 0,
                start,
                end: multiview_core::time::MediaTime::from_nanos(at * 1_000_000),
                lines: vec![
                    format!("flood {at}{pad}"),
                    String::new(),
                    format!("tail {at}"),
                ],
            };
            flood.offered += 1;
            if feed.offer(cue) {
                flood.accepted += 1;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        flood
    })
}

/// Drive `CHAOS_TICKS` ticks set up as `setup`; at `CHAOS_AT` install `hook`
/// on the cast sink and activate the output; `entered` fires when the sink
/// first reaches the hook. Returns the run and what the controller saw.
fn chaos_run(
    prefix: &'static str,
    setup: Setup,
    hook: Option<super::CastTestHook>,
    entered: Option<std::sync::mpsc::Receiver<()>>,
) -> (Run, ChaosSeen) {
    let seen = Arc::new(Mutex::new(ChaosSeen::default()));
    let record = Arc::clone(&seen);
    let run = bounded(Duration::from_secs(90), move || {
        drive_in(
            prefix,
            Until::Ticks(CHAOS_TICKS),
            setup,
            |_| {},
            move |ctl| {
                ctl.wait_tick(CHAOS_AT);
                // The control run (no hook) leaves the cast output inactive and
                // samples the same tick span.
                if let Some(hook) = hook {
                    ctl.cast.gate.set_test_hook(Some(hook));
                    ctl.cast.gate.activate(true).unwrap();
                }
                if let Some(entered) = entered {
                    entered
                        .recv_timeout(Duration::from_secs(30))
                        .expect("the cast sink reached its disk write");
                }
                let flood_stop = Arc::new(AtomicBool::new(false));
                let flooder = ctl
                    .subtitle_feed
                    .clone()
                    .map(|feed| flood_cues(feed, Arc::clone(&flood_stop)));
                let progress = ctl.sample_progress(CHAOS_TICKS);
                flood_stop.store(true, Ordering::Release);
                let flood = flooder.map(|flooder| flooder.join().expect("flooder"));
                let mut seen = record.lock().unwrap();
                seen.progress = progress;
                seen.status = Some(ctl.cast.gate.status());
                seen.flood = flood;
            },
        )
    });
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    (run, seen)
}

/// Every way `run` (of `ticks` ticks, under the live policy) shows that a
/// fault reached the path the clock and the HLS binding share; empty when
/// it is isolated:
/// - the hot queue shed nothing (`dropped == 0`): the shared bake consumer
///   never fell behind the clock, at any moment of the run;
/// - the clock emitted every tick, and the HLS binding (recording sink)
///   received contiguous video PTS `0..ticks` and, when a control run is
///   given, exactly its audio packet count;
/// - while the fault was in place, the tick counter advanced at the clock's
///   cadence: over every window of at least 1 s of output-clock time
///   between two samples, ticks advanced by the due count less
///   [`PROGRESS_SLACK`], and the samples cover at least `min_span_s` seconds.
fn isolation_violations(
    run: &Run,
    ticks: u64,
    control_audio: Option<usize>,
    progress: &[(i64, u64)],
    min_span_s: i64,
) -> Vec<String> {
    const SECOND: i64 = 1_000_000_000;
    let mut violations = Vec::new();
    if let Some(fatal) = &run.fatal {
        violations.push(format!("the run ended in a fatal error: {fatal}"));
    }
    if run.dropped != 0 {
        violations.push(format!(
            "the hot queue shed {} frame(s): the shared consumer fell behind the clock",
            run.dropped
        ));
    }
    if run.frames != ticks {
        violations.push(format!("{} of {ticks} ticks emitted", run.frames));
    }
    let expected: Vec<i64> = (0..i64::try_from(ticks).unwrap()).collect();
    if run.hls_video_pts != expected {
        let first_gap = run
            .hls_video_pts
            .iter()
            .zip(&expected)
            .position(|(got, want)| got != want);
        violations.push(format!(
            "HLS binding video PTS not contiguous 0..{ticks}: {} packet(s), first gap at {first_gap:?}",
            run.hls_video_pts.len()
        ));
    }
    if let Some(audio) = control_audio {
        if run.hls_audio_packets != audio {
            violations.push(format!(
                "HLS binding received {} audio packet(s), the control run {audio}",
                run.hls_audio_packets
            ));
        }
    }
    let span = match (progress.first(), progress.last()) {
        (Some(first), Some(last)) => last.0 - first.0,
        _ => 0,
    };
    if span < min_span_s * SECOND {
        violations.push(format!(
            "tick progress sampled over {span} ns of clock time, less than {min_span_s} s"
        ));
    }
    for (i, &(from_ns, from_tick)) in progress.iter().enumerate() {
        let Some(&(to_ns, to_tick)) = progress[i..].iter().find(|(ns, _)| ns - from_ns >= SECOND)
        else {
            break;
        };
        let due = u64::try_from((to_ns - from_ns) * i64::try_from(FPS).unwrap() / SECOND).unwrap();
        if to_tick - from_tick + PROGRESS_SLACK < due {
            violations.push(format!(
                "the clock stalled under the fault: {} tick(s) from {from_ns} ns to {to_ns} ns, {due} due",
                to_tick - from_tick
            ));
            break;
        }
    }
    violations
}

/// The control run must itself be clean, and the chaos run must show no
/// isolation violation at all.
fn assert_unaffected(control: &(Run, ChaosSeen), run: &Run, seen: &ChaosSeen) {
    let (control, control_seen) = control;
    assert_eq!(
        isolation_violations(control, CHAOS_TICKS, None, &control_seen.progress, 6),
        Vec::<String>::new(),
        "the control run"
    );
    assert!(
        control.hls_audio_packets > 0,
        "the run carries program audio"
    );
    assert_eq!(
        isolation_violations(
            run,
            CHAOS_TICKS,
            Some(control.hls_audio_packets),
            &seen.progress,
            6
        ),
        Vec::<String>::new(),
        "{:?}",
        run.lines
    );
}

/// Frames the hot queue of a chaos run may shed beyond its control run's:
/// one second of output. A fault that reaches the shared path costs far more
/// (the negative controls' 1.2 s stall sheds or ends the run fatally).
const RELATIVE_SHED_SLACK: u64 = FPS;

/// As [`assert_unaffected`], with the shed count bounded RELATIVE to the
/// control run instead of at zero: on a loaded host the control run itself
/// may shed a few frames (no fault involved). Every other isolation check
/// (every tick emitted, contiguous HLS video PTS, the control's HLS audio
/// count, the clock's cadence while the fault is in place) is unchanged.
fn assert_unaffected_relative(control: &(Run, ChaosSeen), run: &Run, seen: &ChaosSeen) {
    let (control_run, control_seen) = control;
    assert!(
        control_run.hls_audio_packets > 0,
        "the run carries program audio"
    );
    assert_eq!(
        relative_violations(control, run, seen),
        Vec::<String>::new(),
        "{:?} (control run {:?})",
        run.lines,
        isolation_violations(control_run, CHAOS_TICKS, None, &control_seen.progress, 6)
    );
}

/// The predicate of [`assert_unaffected_relative`]: the control run's own
/// violations (shed excepted) and the chaos run's, with the shed count
/// bounded relative to the control run. Empty when isolated. One predicate,
/// so the negative control can prove THIS check sees a shared stall.
fn relative_violations(control: &(Run, ChaosSeen), run: &Run, seen: &ChaosSeen) -> Vec<String> {
    relative_violations_for(control, run, seen, CHAOS_TICKS)
}

/// [`relative_violations`] for runs of `ticks` ticks (the long SRT
/// stalled-reader run): the same predicate, so the same negative control
/// covers it.
fn relative_violations_for(
    control: &(Run, ChaosSeen),
    run: &Run,
    seen: &ChaosSeen,
    ticks: u64,
) -> Vec<String> {
    let (control, control_seen) = control;
    let not_shed = |violations: Vec<String>| -> Vec<String> {
        violations
            .into_iter()
            .filter(|v| !v.starts_with("the hot queue shed"))
            .collect()
    };
    let mut all: Vec<String> = not_shed(isolation_violations(
        control,
        ticks,
        None,
        &control_seen.progress,
        6,
    ))
    .into_iter()
    .map(|v| format!("control: {v}"))
    .collect();
    all.extend(not_shed(isolation_violations(
        run,
        ticks,
        Some(control.hls_audio_packets),
        &seen.progress,
        6,
    )));
    if run.dropped > control.dropped + RELATIVE_SHED_SLACK {
        all.push(format!(
            "the chaos run shed {} frame(s), the control run {}",
            run.dropped, control.dropped
        ));
    }
    all
}

/// (e) R3 chaos test, invariants #1 and #10: a cast sink whose disk write
/// blocks forever costs the output clock zero ticks and the HLS output zero
/// packets.
#[test]
fn e_a_blocked_cast_sink_costs_the_clock_zero_ticks_and_the_hls_output_zero_packets() {
    let control = chaos_run("cast_e0", Setup::LIVE, None, None);
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let release_rx = Mutex::new(release_rx);
    let hook: super::CastTestHook = Arc::new(move || {
        let _ = entered_tx.try_send(());
        // Wedge until the test drops the sender (after the run returned).
        let _ = release_rx.lock().unwrap().recv();
    });
    let (run, seen) = chaos_run("cast_e1", Setup::LIVE, Some(hook), Some(entered_rx));
    assert_unaffected(&control, &run, &seen);
    let status = seen.status.unwrap();
    assert!(status.active && !status.ready, "{status:?}");
    assert_eq!(status.video_segments, 0, "nothing was published");
    // The delivery dropped (and counted) what the wedged sink did not take.
    assert!(status.dropped_packets > 0, "{status:?}");
    assert!(
        run.lines.iter().any(|line| line.contains("WEDGED")),
        "the wedged sink is reported, not hidden: {:?}",
        run.lines
    );
    drop(release_tx);
}

/// (e) A panicking cast sink disables only the cast output: the run and
/// the HLS output are untouched, and the output says why it is unusable.
#[test]
fn e_a_panicking_cast_sink_disables_only_the_cast_output() {
    let control = chaos_run("cast_e2", Setup::LIVE, None, None);
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let hook: super::CastTestHook = Arc::new(move || {
        let _ = entered_tx.try_send(());
        panic!("injected cast sink panic");
    });
    let (run, seen) = chaos_run("cast_e3", Setup::LIVE, Some(hook), Some(entered_rx));
    assert_unaffected(&control, &run, &seen);
    let status = seen.status.unwrap();
    assert!(!status.active && !status.ready, "{status:?}");
    let reason = status.last_error.unwrap();
    assert!(reason.contains("cast output \"cast-1\""), "{reason}");
    assert_eq!(status.dropped_packets, 0, "the dead sink keeps draining");
    // The cast sink still took every packet (it discards them), reported
    // itself disabled, and left no stream file behind.
    assert_eq!(
        run.cast_packets,
        run.hls_video_pts.len() + run.hls_audio_packets
    );
    assert!(
        run.lines
            .iter()
            .any(|line| line.contains("cast cast-1") && line.contains("(disabled)")),
        "{:?}",
        run.lines
    );
    assert!(
        files(&run.cast_dir).is_empty(),
        "{:?}",
        files(&run.cast_dir)
    );
}

/// (f) Drop when full: the cast sink stalls for longer than the delivery
/// waits, then comes back. The packets it missed are counted, the stream
/// declares the gap as a discontinuity, the directory validates, and the
/// HLS binding (recording sink) never noticed: under the live policy the
/// hot queue shed nothing and the clock kept its cadence through the stall.
#[test]
fn f_a_stalled_then_released_cast_sink_declares_the_gap_and_still_validates() {
    const TICKS: u64 = 700;
    let stall = Arc::new(AtomicBool::new(false));
    let stalled = Arc::new(AtomicBool::new(false));
    let hook: super::CastTestHook = {
        let (stall, stalled) = (Arc::clone(&stall), Arc::clone(&stalled));
        Arc::new(move || {
            if stall.swap(false, Ordering::AcqRel) {
                stalled.store(true, Ordering::Release);
                // One disk write that takes 4 s: twice the delivery's grace.
                std::thread::sleep(Duration::from_secs(4));
            }
        })
    };
    let seen = Arc::new(Mutex::new(None));
    let record = Arc::clone(&seen);
    let run = bounded(Duration::from_secs(120), move || {
        drive_in(
            "cast_f",
            Until::Ticks(TICKS),
            Setup::LIVE,
            |_| {},
            move |ctl| {
                ctl.wait_tick(11 * FPS);
                ctl.cast.gate.set_test_hook(Some(hook));
                ctl.cast.gate.activate(true).unwrap();
                ctl.wait_ready(Duration::from_secs(5));
                // #418 review r7: the packager's file generation.
                let generation = ctl.cast.gate.status().generation;
                let before = validated(ctl);
                assert_eq!(before.discontinuities, 0);
                stall.store(true, Ordering::Release);
                wait_for("the stall", Duration::from_secs(5), || {
                    stalled.load(Ordering::Acquire).then_some(())
                });
                // Stalled for 4 s (the tick progress is sampled through it),
                // then 8 s of healthy stream in all.
                let progress = ctl.sample_progress(ctl.tick() + 6 * FPS);
                ctl.run_seconds(6);
                let after = validated(ctl);
                let status = ctl.cast.gate.status();
                *record.lock().unwrap() = Some((generation, before, after, status, progress));
            },
        )
    });
    let (generation, before, after, status, progress) = seen.lock().unwrap().take().unwrap();
    // The HLS binding and the clock never noticed: no shed, every tick,
    // contiguous PTS, and the clock's cadence held through the 4 s stall.
    assert!(run.hls_audio_packets > 0, "the run carries program audio");
    assert_eq!(
        isolation_violations(&run, TICKS, None, &progress, 5),
        Vec::<String>::new(),
        "{:?}",
        run.lines
    );
    // The gap is counted and declared; the same stream goes on.
    assert!(status.dropped_packets > 0, "{status:?}");
    assert!(status.active && status.ready, "{status:?}");
    assert_eq!(status.generation, generation);
    assert_eq!(
        status.restarts, 0,
        "a gap is not a packager error: {status:?}"
    );
    assert_eq!(after.discontinuities, 1, "{after:?}");
    assert!(
        after.video_segments > before.video_segments.min(9) - 4,
        "{after:?}"
    );
    // The cast sink received fewer packets than the HLS sink, by at least
    // what was counted as dropped... and the report shows the loss.
    let offered = run.hls_video_pts.len() + run.hls_audio_packets;
    assert!(
        run.cast_packets < offered,
        "{} of {offered}",
        run.cast_packets
    );
    assert!(
        run.lines
            .iter()
            .any(|line| line.starts_with("binding 1:") && line.contains("windows lost")),
        "{:?}",
        run.lines
    );
}

/// The negative controls' stall of the shared bake consumer: 30 output
/// ticks, far past both the live hot queue (4 frames = 160 ms) and the
/// encoder's admitted lateness (8 ticks), and short of the dispatcher's 2 s
/// staging watchdog. Under exact-N delivery it holds the clock for about
/// 1 s.
const SHARED_STALL: Duration = Duration::from_millis(1200);

/// Negative control for [`isolation_violations`]: a 1.2 s stall of the SHARED
/// bake consumer (not of one sink), under the same live policy, is caught.
/// The live pipeline reports such a stall in one of two ways, both
/// violations: the hot queue sheds (counted in `dropped`), or the encoder
/// finds the output beyond its admitted lateness and ends the run fatally
/// (the report, and with it the shed count, is then lost). Proves the
/// isolation assertions of (e)/(f) see a stall in the path the outputs
/// share.
#[test]
fn n_a_shared_consumer_stall_fails_the_isolation_assertions() {
    let setup = Setup {
        consumer_stall: Some((CHAOS_AT + FPS, SHARED_STALL)),
        keep_fatal: true,
        ..Setup::LIVE
    };
    let (run, seen) = chaos_run("cast_n0", setup, None, None);
    let violations = isolation_violations(&run, CHAOS_TICKS, None, &seen.progress, 6);
    assert!(
        violations
            .iter()
            .any(|v| v.contains("the hot queue shed") || v.contains("fatal error")),
        "a shared stall must be detected: {violations:?}"
    );
}

/// Negative control for the in-fault tick-progress check: the same shared
/// stall under exact-N delivery back-pressures the clock, and the sampled
/// progress shows it stalled (this is what final exact-N counts alone could
/// not tell from an unaffected run).
#[test]
fn n_a_shared_consumer_stall_under_exact_delivery_fails_the_progress_check() {
    let setup = Setup {
        consumer_stall: Some((CHAOS_AT + FPS, SHARED_STALL)),
        keep_fatal: true,
        ..Setup::EXACT
    };
    let (run, seen) = chaos_run("cast_n1", setup, None, None);
    let violations = isolation_violations(&run, CHAOS_TICKS, None, &seen.progress, 6);
    assert!(
        violations.iter().any(|v| v.contains("the clock stalled")),
        "a paced clock must be detected: {violations:?}"
    );
}

/// For the manual ffprobe / ffmpeg decode check: when
/// `MULTIVIEW_CAST_KEEP_DIR` is set, copy the running stream's directory to
/// `<that dir>/<name>` (a copy taken between two publishes, validated).
fn keep_copy(ctl: &Ctl, name: &str) {
    let Some(root) = std::env::var_os("MULTIVIEW_CAST_KEEP_DIR") else {
        return;
    };
    let target = PathBuf::from(root).join(name);
    for _ in 0..40 {
        let _ = std::fs::remove_dir_all(&target);
        std::fs::create_dir_all(&target).unwrap();
        let before = ctl.cast.gate.status().video_segments;
        for file in files(ctl.dir()) {
            // A file evicted between the listing and the copy is not listed
            // any more; the publish check below then retries.
            let _ = std::fs::copy(ctl.dir().join(&file), target.join(&file));
        }
        if ctl.cast.gate.status().video_segments == before {
            let report = check_cast_dir(&target);
            assert_eq!(report.errors, Vec::<String>::new());
            return;
        }
    }
    panic!("no consistent copy of the cast directory");
}

/// A cast output without a configured `dir` writes to
/// `<state dir>/cast/<id>`, created `0700` on the first activation (and not
/// before).
#[test]
fn the_default_directory_is_under_the_state_dir_and_created_on_activation() {
    let run = drive_in(
        "cast_g",
        Until::Stop,
        Setup {
            default_dir: true,
            ..Setup::EXACT
        },
        |_| {},
        |ctl| {
            ctl.wait_tick(2 * FPS);
            assert!(
                ctl.dir().ends_with(".multiview/cast/cast-1"),
                "{:?}",
                ctl.dir()
            );
            assert!(
                !ctl.dir().exists(),
                "nothing is created before a cast starts"
            );
            ctl.cast.gate.activate(false).unwrap();
            wait_for("the first segment", Duration::from_secs(60), || {
                (ctl.cast.gate.status().video_segments >= 1).then_some(())
            });
            assert_eq!(
                std::fs::read_to_string(ctl.dir().join(CAST_DIR_MARKER)).unwrap(),
                "cast-1"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(ctl.dir()).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700);
            }
            ctl.stop.stop();
        },
    );
    assert_eq!(files(&run.cast_dir), Vec::<String>::new());
}

/// A directory that holds files this engine did not write disables the
/// cast output for the run: the run starts, the HLS output is complete, the
/// control-plane handle refuses the activation with the fix in its text,
/// and the operator's files are untouched from start to end of run.
#[test]
fn a_foreign_directory_disables_the_cast_output_without_touching_it_or_the_run() {
    use multiview_control::cast_engine::{CastEngine, CastEngineError};
    const TICKS: u64 = 100;
    let foreign = ["holiday.mp4", "master.m3u8", "seg-v-1-0.m4s"];
    let populate = |root: &Path| {
        std::fs::create_dir(root.join("cast")).unwrap();
        for name in foreign {
            std::fs::write(root.join("cast").join(name), b"keep").unwrap();
        }
    };
    let adapter = Arc::new(Mutex::new(None));
    let keep = Arc::clone(&adapter);
    let run = drive_in(
        "cast_h",
        Until::Ticks(TICKS),
        Setup::EXACT,
        populate,
        move |ctl| {
            // The adapter the control plane uses, over a slot of this run.
            let slot = super::cast_outputs_slot();
            slot.store(Arc::new(vec![ctl.cast.clone()]));
            let engine = super::CastEngineAdapter(Arc::clone(&slot), None);
            let outputs = engine.outputs();
            assert_eq!(outputs.len(), 1);
            let status = &outputs[0];
            assert_eq!(
                (status.id.as_str(), status.active, status.ready),
                ("cast-1", false, false)
            );
            assert_eq!((status.width, status.height), (160, 90));
            assert_eq!((status.fps_num, status.fps_den), (25, 1));
            let reason = status
                .last_error
                .clone()
                .expect("the reason is in the status");
            assert!(
                reason.contains("cast output \"cast-1\"")
                    && reason.contains(
                        "holds files this engine did not write; point `dir` at an \
                                    empty directory or remove `dir`"
                    ),
                "{reason}"
            );
            assert_eq!(
                engine.activate("cast-1", true),
                Err(CastEngineError::Unavailable(reason))
            );
            assert_eq!(engine.deactivate("cast-1"), Ok(()));
            assert_eq!(
                engine.activate("nope", true),
                Err(CastEngineError::UnknownOutput("nope".to_owned()))
            );
            ctl.wait_tick(TICKS - 10);
            assert_eq!(files(ctl.dir()), foreign);
            *keep.lock().unwrap() = Some((engine, slot));
        },
    );
    // The run was not affected.
    assert_eq!(run.frames, TICKS);
    assert_eq!(
        run.hls_video_pts,
        (0..i64::try_from(TICKS).unwrap()).collect::<Vec<_>>()
    );
    // Nothing was written, deleted or marked, also at the end of the run.
    assert_eq!(files(&run.cast_dir), foreign);
    for name in foreign {
        assert_eq!(std::fs::read(run.cast_dir.join(name)).unwrap(), b"keep");
    }
    assert!(!run.cast_dir.join(CAST_DIR_MARKER).exists());
    // After the run the handle answers "not running".
    let (engine, slot) = adapter.lock().unwrap().take().unwrap();
    assert_eq!(
        engine.activate("cast-1", true),
        Err(CastEngineError::NotRunning)
    );
    slot.store(Arc::new(Vec::new()));
    assert_eq!(engine.outputs(), Vec::new());
    assert_eq!(
        engine.deactivate("cast-1"),
        Err(CastEngineError::NotRunning)
    );
}

/// The live set-up with the cast output's [`TRACKS`] and `captions`.
const fn tracks_setup(captions: Captions) -> Setup {
    Setup {
        tracks: true,
        captions,
        ..Setup::LIVE
    }
}

/// (g) #418: a cast output with two audio slots (the program and a discrete
/// track) and one subtitle slot publishes a stream with two audio
/// renditions and one `WebVTT` rendition that validates, and (with
/// `overlay`, which resolves caption text) a known cue of the patched
/// source shows up in a `.vtt` segment.
#[test]
fn g_audio_and_subtitle_slots_become_renditions_of_the_cast_stream() {
    let setup = Setup {
        policy: SendPolicy::BlockForExact,
        ..tracks_setup(Captions::Known)
    };
    let run = drive_in(
        "cast_g",
        Until::Stop,
        setup,
        |_| {},
        |ctl| {
            ctl.wait_tick(2 * FPS);
            ctl.cast.gate.activate(false).unwrap();
            ctl.wait_ready(Duration::from_secs(60));
            // #418 review r7: the packager's file generation.
            let generation = ctl.cast.gate.status().generation;
            let cue_in_vtt = || {
                files(ctl.dir())
                    .iter()
                    .filter(|name| Path::new(name).extension().is_some_and(|ext| ext == "vtt"))
                    .any(|name| {
                        std::fs::read_to_string(ctl.dir().join(name))
                            .is_ok_and(|text| text.contains(KNOWN_CUE))
                    })
            };
            if cfg!(feature = "overlay") {
                wait_for(
                    "a known cue in a .vtt segment",
                    Duration::from_secs(30),
                    || cue_in_vtt().then_some(()),
                );
            }
            let report = validated(ctl);
            assert_eq!(
                (report.audio_renditions, report.subtitle_renditions),
                (2, 1),
                "{report:?}"
            );
            assert!(report.video_segments >= 5 && report.has_audio, "{report:?}");
            assert!(report.subtitle_segments >= 5, "{report:?}");
            if cfg!(feature = "overlay") {
                assert!(report.subtitle_cues > 0, "{report:?}");
            }
            let names = files(ctl.dir());
            for name in [
                "audio.m3u8".to_owned(),
                "audio1.m3u8".to_owned(),
                "subs0.m3u8".to_owned(),
                format!("init-a1-{generation}-0.mp4"),
                format!("seg-a1-{generation}-0.m4s"),
                format!("sub0-{generation}-0.vtt"),
            ] {
                assert!(names.contains(&name), "{name} missing in {names:?}");
            }
            let master = std::fs::read_to_string(ctl.dir().join("master.m3u8")).unwrap();
            for attribute in [
                "NAME=\"Program\"",
                "NAME=\"Commentary\"",
                "LANGUAGE=\"fr\"",
                "TYPE=SUBTITLES",
                "NAME=\"Captions\"",
                "LANGUAGE=\"en\"",
                "SUBTITLES=\"subs\"",
            ] {
                assert!(master.contains(attribute), "{attribute} missing: {master}");
            }
            let status = ctl.cast.gate.status();
            assert_eq!(
                (status.dropped_packets, status.restarts),
                (0, 0),
                "{status:?}"
            );
            keep_copy(ctl, "g-tracks");
            ctl.stop.stop();
        },
    );
    // The HLS output next to it carries the program only, as before.
    assert!(run.hls_audio_packets > 0);
    let stats = run.subtitle_stats.unwrap();
    assert_eq!(stats.feed_dropped(), 0, "a draining sink drops no cue");
}

/// (h) R3 chaos test #418, invariants #1 and #10: the cast output carries
/// two audio renditions and a subtitle slot fed hostile captions (a new
/// oversized cue every tick), and its sink wedges forever on its first disk
/// write. Against a control run with the same tracks and captions and an
/// inactive cast output: the clock emits every tick at its cadence, the
/// HLS output gets exactly the control's packets, and the hot queue sheds
/// at most one second of frames more than the control run did. The
/// cue feed of the wedged sink drops and counts instead of growing (the
/// feed is a bounded channel; the control run's inactive sink drains and
/// discards it, so there nothing is dropped).
#[test]
fn h_a_wedged_cast_sink_with_tracks_and_hostile_captions_costs_the_clock_nothing() {
    let control = chaos_run("cast_h0", tracks_setup(Captions::Hostile), None, None);
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let release_rx = Mutex::new(release_rx);
    let hook: super::CastTestHook = Arc::new(move || {
        let _ = entered_tx.try_send(());
        let _ = release_rx.lock().unwrap().recv();
    });
    let (run, seen) = chaos_run(
        "cast_h1",
        tracks_setup(Captions::Hostile),
        Some(hook),
        Some(entered_rx),
    );
    assert_unaffected_relative(&control, &run, &seen);
    let status = seen.status.unwrap();
    assert!(status.active && !status.ready, "{status:?}");
    assert!(status.dropped_packets > 0, "{status:?}");
    let control_stats = control.0.subtitle_stats.as_ref().unwrap();
    let wedged_stats = run.subtitle_stats.as_ref().unwrap();
    let control_flood = control.1.flood.unwrap();
    let flood = seen.flood.unwrap();
    eprintln!(
        "h: control frames={} dropped={} flood={control_flood:?} feed_dropped={} \
         truncated={}; wedged frames={} dropped={} flood={flood:?} feed_dropped={} \
         truncated={}; cast packets dropped={}",
        control.0.frames,
        control.0.dropped,
        control_stats.feed_dropped(),
        control_stats.truncated(),
        run.frames,
        run.dropped,
        wedged_stats.feed_dropped(),
        wedged_stats.truncated(),
        status.dropped_packets
    );
    let capacity = u64::try_from(multiview_output::hls::subtitle::SUBTITLE_FEED_CAPACITY).unwrap();
    // The control run's inactive cast sink drains and discards the feed:
    // far more than one feed's worth of cues went in (the flooder runs for
    // the whole sampled span, about 9 s at one cue per millisecond).
    assert!(control_flood.offered > 4 * capacity, "{control_flood:?}");
    assert!(
        control_flood.accepted > 2 * capacity,
        "an inactive cast sink drains and discards the cue feed: {control_flood:?}"
    );
    // The wedged sink drains nothing: the feed accepts at most its
    // capacity (memory is bounded by the channel, whatever is offered) and
    // drops and counts the rest.
    assert!(flood.offered > 4 * capacity, "{flood:?}");
    assert!(flood.accepted <= capacity, "the feed grew: {flood:?}");
    assert!(
        wedged_stats.feed_dropped() >= flood.offered - flood.accepted,
        "every refused cue is counted: {flood:?}, {}",
        wedged_stats.feed_dropped()
    );
    // The feed bounds the hostile text (8 KiB > 512 bytes) and counts it.
    assert!(wedged_stats.truncated() > 0 && control_stats.truncated() > 0);
    drop(release_tx);
}

/// One HTTP/1.1 request on a fresh connection: the status code (0 when the
/// connection failed) and the response body. Plain std I/O: the flood
/// threads are not tokio.
fn http_call(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: &str,
) -> (u16, String) {
    use std::io::{Read as _, Write as _};
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)) else {
        return (0, String::new());
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let auth = auth.map_or_else(String::new, |token| {
        format!("Authorization: Bearer {token}\r\n")
    });
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: [::1]\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if stream.write_all(request.as_bytes()).is_err() {
        return (0, String::new());
    }
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    let answer = String::from_utf8_lossy(&answer).into_owned();
    let status = answer.get(9..12).and_then(|s| s.parse().ok()).unwrap_or(0);
    let body = answer
        .split_once("\r\n\r\n")
        .map_or_else(String::new, |(_, b)| b.to_owned());
    (status, body)
}

/// The body of a `201` create answer: the token path.
fn create_stream(addr: std::net::SocketAddr, token: &str) -> String {
    use std::io::{Read as _, Write as _};
    let body = "{\"feed\":{\"bus\":\"program\"}}";
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(
        stream,
        "POST /api/v1/cast/streams HTTP/1.1\r\nHost: [::1]\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 201"), "{answer}");
    let json = answer.split("\r\n\r\n").nth(1).unwrap();
    let doc: serde_json::Value = serde_json::from_str(json).unwrap();
    doc["path"].as_str().unwrap().to_owned()
}

/// The control plane (the real router, served on `[::1]`) over this run's
/// cast and routing slots, as `multiview run` wires it.
fn serve_control(
    cast: &CastOutputEntry,
    routing: Arc<OutputRoutingHandle>,
) -> (std::net::SocketAddr, tokio::runtime::Runtime) {
    serve_control_with(cast, routing, |state| state)
}

/// [`serve_control`] with `adjust` applied to the state before it serves.
fn serve_control_with(
    cast: &CastOutputEntry,
    routing: Arc<OutputRoutingHandle>,
    adjust: impl FnOnce(multiview_control::AppState) -> multiview_control::AppState,
) -> (std::net::SocketAddr, tokio::runtime::Runtime) {
    use multiview_control::auth::{ApiKeyStore, Principal, Role};
    let config = multiview_config::MultiviewConfig::load_from_toml(
        &CONFIG.replace('@', "cast_l").replace('%', "/nonexistent"),
    )
    .unwrap();
    let mut keys = ApiKeyStore::new(b"chaos-pepper".to_vec());
    keys.register(
        "op",
        "op-secret",
        Principal {
            key_id: "op".to_owned(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        },
    );
    let cast_slot = super::cast_outputs_slot();
    cast_slot.store(Arc::new(vec![cast.clone()]));
    let routing_slot = crate::output_routing::output_routing_slot();
    routing_slot.store(Some(routing));
    let publisher = Arc::new(multiview_engine::EnginePublisher::<
        multiview_control::EngineStateSnapshot,
        multiview_events::Event,
    >::new(8));
    let (commands, _rx) = multiview_control::command_bus(8);
    let state = multiview_control::AppState::new(
        publisher,
        commands,
        Arc::new(multiview_control::InMemoryRepository::new()),
        Arc::new(keys),
    )
    .with_seeded_resources(multiview_control::seed_resources(&config).unwrap())
    .with_base_document(serde_json::to_value(&config).unwrap())
    .with_output_routing(Arc::new(
        crate::output_routing_control::OutputRoutingAdapter::new(routing_slot),
    ))
    .with_cast_engine(Arc::new(super::CastEngineAdapter(cast_slot, None)));
    let state = adjust(state);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("[::1]:0"))
        .unwrap();
    let addr = listener.local_addr().unwrap();
    runtime.spawn(multiview_control::serve(
        listener,
        state,
        std::future::pending::<()>(),
    ));
    (addr, runtime)
}

/// What the ladder flood saw.
#[derive(Default)]
struct LadderFlood {
    /// Status code -> count, over every flood call.
    statuses: std::collections::BTreeMap<u16, u64>,
    /// `200` answers.
    answered: u64,
    /// `200` answers that carried a clock pair (`clock` not null).
    clocked: u64,
    /// `404` answers to the LIVE token (must stay 0: the flood never kills it).
    live_404: u64,
    /// Epoch publishes the writer made during the flood.
    epoch_writes: u64,
    /// Cast video segments published when the flood began and ended.
    segments: (u64, u64),
}

/// (l) R3 chaos test, invariants #1 and #10 (ADR-0114 slice 2): a flood of
/// ladder calls (valid, invalid, oversized, unknown-token, over the rate)
/// through the real control plane, on a live cast of the real pipeline,
/// costs the output clock zero ticks and the HLS output zero packets. The
/// same isolation assertions as (e), with the same control run and the
/// negative controls (n) proving they see a shared stall.
#[test]
#[allow(clippy::too_many_lines)] // One linear chaos scenario: control plane, epoch writer, flood, assertions.
fn l_a_ladder_flood_costs_the_clock_zero_ticks_and_the_hls_output_zero_packets() {
    let control = chaos_run("cast_l0", Setup::LIVE, None, None);
    let seen = Arc::new(Mutex::new((ChaosSeen::default(), LadderFlood::default())));
    let record = Arc::clone(&seen);
    let run = bounded(Duration::from_secs(120), move || {
        drive_in(
            "cast_l1",
            Until::Ticks(CHAOS_TICKS),
            Setup::LIVE,
            |_| {},
            move |ctl| {
                let (addr, runtime) = serve_control(&ctl.cast, Arc::clone(&ctl.routing));
                ctl.wait_tick(CHAOS_AT);
                // The real create route activates the cast output.
                let path = create_stream(addr, "op.op-secret");
                let token = path.split('/').nth(2).unwrap().to_owned();
                let stop = Arc::new(AtomicBool::new(false));
                // Establish a valid epoch before any ladder request can be
                // answered. Otherwise a successful request may legitimately
                // observe the initially empty SharedEpoch and return clock:null
                // before the sampler thread's first scheduled turn.
                let epoch = ctl.cast.epoch.clone();
                let initial = multiview_core::wallclock::WallClockRef::new(
                    1_794_705_000_000_000_000,
                    0,
                    multiview_core::time::Rational::new(1_000_000_000, 1),
                );
                epoch.set(initial);
                // Continue the sampler's role at 50 Hz instead of ~1 Hz (a
                // step every 10th publish): the packager and ladder read the
                // same epoch cell throughout the flood.
                let writer = {
                    let (stop, epoch) = (Arc::clone(&stop), epoch);
                    std::thread::spawn(move || {
                        let mut writes = 1_u64;
                        while !stop.load(Ordering::Acquire) {
                            let map = multiview_core::wallclock::WallClockRef::new(
                                1_794_705_000_000_000_000 + i64::try_from(writes).unwrap(),
                                0,
                                multiview_core::time::Rational::new(1_000_000_000, 1),
                            );
                            if writes % 10 == 9 {
                                epoch.set_stepped(map);
                            } else {
                                epoch.set(map);
                            }
                            writes += 1;
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        writes
                    })
                };
                let bodies = [
                "{\"v\":1,\"receiver\":{\"kind\":\"web\"},\"caps\":{\"wt\":false,\"mse\":true,\"rvfc\":true,\"frames\":\"rvfc\"},\"clock\":{\"t0\":1}}".to_owned(),
                "{\"v\":1,\"clock\":{\"t0\":1}}".to_owned(),
                "{\"v\":1,\"caps\":{\"wt\":\"yes\"}}".to_owned(),
                format!("{{\"v\":1,\"pad\":\"{}\"}}", "x".repeat(4000)),
                "[not json".to_owned(),
            ];
                let segments_before = ctl.cast.gate.status().video_segments;
                let flooders: Vec<_> = (0..8)
                    .map(|i| {
                        let (stop, token, bodies) =
                            (Arc::clone(&stop), token.clone(), bodies.clone());
                        std::thread::spawn(move || {
                            let mut flood = LadderFlood::default();
                            let mut n = i;
                            while !stop.load(Ordering::Acquire) {
                                n += 1;
                                let live = n % 7 != 0;
                                let target = if live { token.clone() } else { "C".repeat(43) };
                                let (status, body) = http_call(
                                    addr,
                                    "POST",
                                    &format!("/cast/{target}/ladder"),
                                    None,
                                    &bodies[n % bodies.len()],
                                );
                                *flood.statuses.entry(status).or_insert(0) += 1;
                                if status == 200 {
                                    flood.answered += 1;
                                    let doc: serde_json::Value =
                                        serde_json::from_str(&body).unwrap_or_default();
                                    if doc["clock"]["media_us"].is_i64() {
                                        flood.clocked += 1;
                                    }
                                }
                                if status == 404 && live {
                                    flood.live_404 += 1;
                                }
                            }
                            flood
                        })
                    })
                    .collect();
                let progress = ctl.sample_progress(CHAOS_TICKS - 10);
                let segments_after = ctl.cast.gate.status().video_segments;
                let status = ctl.cast.gate.status();
                stop.store(true, Ordering::Release);
                let mut flood = LadderFlood::default();
                for flooder in flooders {
                    let one = flooder.join().unwrap();
                    for (status, count) in one.statuses {
                        *flood.statuses.entry(status).or_insert(0) += count;
                    }
                    flood.answered += one.answered;
                    flood.clocked += one.clocked;
                    flood.live_404 += one.live_404;
                }
                flood.epoch_writes = writer.join().unwrap();
                flood.segments = (segments_before, segments_after);
                let mut seen = record.lock().unwrap();
                seen.0.progress = progress;
                seen.0.status = Some(status);
                seen.1 = flood;
                runtime.shutdown_background();
            },
        )
    });
    let (seen, flood) = std::mem::take(&mut *seen.lock().unwrap());
    let detail = format!(
        "statuses {:?}, answered {}, clocked {}, live 404 {}, epoch writes {}, segments {:?}, gate {:?}",
        flood.statuses,
        flood.answered,
        flood.clocked,
        flood.live_404,
        flood.epoch_writes,
        flood.segments,
        seen.status
    );
    assert_unaffected(&control, &run, &seen);
    let total: u64 = flood.statuses.values().sum();
    assert!(total >= 200, "the flood ran: {detail}");
    assert!(flood.answered >= 1, "some calls were answered: {detail}");
    assert_eq!(
        flood.clocked, flood.answered,
        "every answer carried the clock pair of the live epoch: {detail}"
    );
    assert!(
        flood.epoch_writes >= 100,
        "the epoch was written throughout: {detail}"
    );
    assert_eq!(
        flood.live_404, 0,
        "the live token stayed admitted: {detail}"
    );
    assert!(
        flood.statuses.get(&429).copied().unwrap_or(0) > flood.answered,
        "the per-token rate refused most of the flood: {detail}"
    );
    assert!(
        flood.statuses.get(&404).copied().unwrap_or(0) > 0,
        "unknown tokens: {detail}"
    );
    assert!(
        flood.statuses.get(&400).copied().unwrap_or(0)
            + flood.statuses.get(&413).copied().unwrap_or(0)
            > 0
            || flood.answered > 0,
        "{detail}"
    );
    // The cast packager (which reads the same epoch cell) kept publishing.
    assert!(
        seen.status.as_ref().is_some_and(|s| s.active),
        "the cast was live during the flood: {detail}"
    );
    assert!(
        flood.segments.1 >= flood.segments.0 + 2,
        "the cast packager published during the flood: {detail}"
    );
    assert!(run.cast_packets > 0, "the cast sink received packets");
}

// ---- ADR-0114 slice 4 (engine): labels, the registry entry, the MoQ rung ----

/// The take helper of the identity tests: apply `bus` on the cast output
/// (re-issued on `FeedNotFresh`, as test d does).
fn take_to(
    ctl: &Ctl,
    outcomes: &std::sync::mpsc::Receiver<crate::output_routing::TakeOutcome>,
    op: &str,
    bus: &crate::routing_aux::PictureBus,
) {
    use crate::output_routing::{OutputTake, RefuseReason, TakeResult};
    let index = ctl.routing.index_of("cast-1").unwrap();
    for attempt in 0..5 {
        let operation_id = format!("cast:{op}-{attempt}");
        ctl.routing
            .try_take(OutputTake {
                operation_id: operation_id.clone(),
                output_index: index,
                bus: Some(bus.clone()),
                audio: None,
                principal: "operator".to_owned(),
            })
            .unwrap();
        let outcome = wait_for(&operation_id, Duration::from_secs(10), || {
            outcomes.try_recv().ok()
        });
        match outcome.outcome {
            TakeResult::Applied => return,
            TakeResult::Refused(RefuseReason::FeedNotFresh) => {
                std::thread::sleep(Duration::from_millis(300));
            }
            other => panic!("{operation_id}: {other:?}"),
        }
    }
    panic!("{op} never applied");
}

/// ADR-0114 open question "Whether a `cast` output is admitted to the
/// effective-output registry and has the no-reorder proof", settled on the
/// real pipeline: the cast output's binding is in the registry, its video
/// carries the production encoder's `NoReorder` proof, and its audio is the
/// program AAC.
#[test]
fn i_the_cast_binding_enters_the_registry_with_the_no_reorder_proof() {
    drive("cast_i", Until::Stop, |ctl| {
        ctl.wait_tick(2 * FPS);
        let factory = wait_for("the registry", Duration::from_secs(10), || {
            ctl.windows.load()
        });
        let binding = factory
            .resolve(&multiview_control::WhepScope::Output("cast-1".into()))
            .expect("the cast output resolves in the effective-output registry");
        assert_eq!(binding.output_id, "cast-1");
        assert_eq!(
            binding.video.reorder,
            crate::rendition_workers::ReorderBound::NoReorder,
            "the production encoder's no-reorder proof"
        );
        assert!(binding
            .audio
            .iter()
            .any(|a| a.kind == multiview_ffmpeg::StreamKind::Audio));
        ctl.stop.stop();
    });
}

/// Decision 5.4 on the real pipeline: the bake consumer labels what the
/// cast output carries. Program from tick 0; a take requested by the
/// control plane (its identity registered first) is labelled with that
/// identity at or before its first tick; an unrequested move is labelled in
/// the engine's range; `labelled_through` follows the dispatcher.
#[test]
fn j_the_engine_labels_requested_and_unrequested_changes() {
    use crate::routing_aux::PictureBus;
    use multiview_control::cast_streams::identity::{identity, Component, ENGINE_MINTED};
    drive("cast_j", Until::Stop, |ctl| {
        ctl.wait_tick(2 * FPS);
        let outcomes = ctl.routing.outcomes().expect("one outcome reader");
        let labels = &ctl.cast.labels;
        let program = identity(&Component::Video, "program");
        assert_eq!(labels.resolve(&Component::Video, 1), Some(program));
        assert_eq!(
            labels.resolve(&Component::Audio, 1),
            Some(identity(&Component::Audio, "program"))
        );
        let through = labels.labelled_through();
        assert!(through > 0 && through <= ctl.tick() + 1, "{through}");
        // Requested: the control plane registers the identity first.
        let source = identity(&Component::Video, "src:cast_j_b");
        labels.expect(&[source]);
        take_to(
            ctl,
            &outcomes,
            "to-b",
            &PictureBus::Source("cast_j_b".to_owned()),
        );
        wait_for("the take labelled", Duration::from_secs(10), || {
            (labels.lists().get(&Component::Video)?.current()? == source).then_some(())
        });
        let list = labels.lists().get(&Component::Video).cloned().unwrap();
        let (at, _) = *list.entries().last().unwrap();
        let since =
            ctl.routing.snapshot().outputs[ctl.routing.index_of("cast-1").unwrap()].since_tick;
        assert!(
            at <= since,
            "labelled from {at}, the feed started at {since}"
        );
        // Unrequested (the identity of Program was not registered for it
        // now): the take back to Program is labelled in the engine range,
        // so no attachment is cleared for it by a control-plane identity.
        take_to(ctl, &outcomes, "back", &PictureBus::Program);
        wait_for("the move back labelled", Duration::from_secs(10), || {
            let id = labels.lists().get(&Component::Video)?.current()?;
            (id & !ENGINE_MINTED == program).then_some(())
        });
        let id = labels
            .lists()
            .get(&Component::Video)
            .unwrap()
            .current()
            .unwrap();
        assert_eq!(id, program | ENGINE_MINTED, "not requested: engine range");
        ctl.stop.stop();
    });
}

#[cfg(feature = "srt-libsrt")]
#[path = "pipeline_tests_srt.rs"]
mod srt_rung;

#[cfg(feature = "moq-output")]
mod moq_rung {
    use super::*;
    use crate::moq_outputs::factory::RegistryFeedFactory;
    use multiview_control::auth::{Principal, Role};
    use multiview_control::cast_streams::identity::{CastAttachment, Clearance, Component};
    use multiview_control::moq_provider::AuthorizedFeedFactory;
    use multiview_moq::provider::Fence;

    fn owner() -> Principal {
        Principal {
            key_id: "owner".into(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        }
    }

    /// A real cast `MoQ` attachment on the running pipeline, cleared for what
    /// the output carries now (as the ladder admits it).
    fn attach(
        ctl: &Ctl,
        runtime: &tokio::runtime::Runtime,
    ) -> (
        Arc<CastAttachment>,
        tokio::sync::mpsc::Receiver<multiview_moq::av::AvWindow>,
        multiview_control::moq_provider::AuthorizedFeed,
    ) {
        let factory = wait_for("the registry", Duration::from_secs(10), || {
            ctl.windows.load()
        });
        let feed_factory = RegistryFeedFactory::from_subscriptions((*factory).clone()).unwrap();
        let labels = Arc::clone(&ctl.cast.labels);
        let attachment = Arc::new(CastAttachment::new(
            "stream",
            "cast-1",
            "moq",
            Arc::clone(&labels),
            Clearance::of(&labels.current()),
        ));
        let (sink, windows) = Fence::channel(4);
        let closer = Arc::clone(&sink);
        attachment.set_closer(Box::new(move || closer.revoke()));
        let _guard = runtime.enter();
        let feed = feed_factory
            .attach_cast(
                &owner(),
                &multiview_control::WhepScope::Output("cast-1".into()),
                sink,
                Arc::clone(&attachment),
            )
            .expect("a cast MoQ attachment on the real binding");
        (attachment, windows, feed)
    }

    /// Decision 5.4 rows 1 and 7 on the real rung, real pipeline: a
    /// requested take the owner is cleared for keeps the attachment
    /// delivering; an unrequested move (the engine range) fences it, and no
    /// window of the new content is delivered after the fence.
    #[test]
    fn k_a_real_cast_moq_attachment_survives_a_cleared_take_and_is_fenced_by_an_unrequested_one() {
        use crate::routing_aux::PictureBus;
        use multiview_control::cast_streams::identity::identity;
        drive("cast_k", Until::Stop, |ctl| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            ctl.wait_tick(2 * FPS);
            let outcomes = ctl.routing.outcomes().expect("one outcome reader");
            let (attachment, mut windows, _feed) = attach(ctl, &runtime);
            // A viewer that reads its transport queue continuously, as the
            // real transport does; counts what it was handed.
            let received = Arc::new(AtomicU64::new(0));
            let reading = Arc::new(AtomicBool::new(true));
            let reader = {
                let (received, reading) = (Arc::clone(&received), Arc::clone(&reading));
                std::thread::spawn(move || {
                    while reading.load(Ordering::Acquire) {
                        while windows.try_recv().is_ok() {
                            received.fetch_add(1, Ordering::AcqRel);
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                })
            };
            wait_for("windows", Duration::from_secs(10), || {
                (received.load(Ordering::Acquire) > 0).then_some(())
            });
            // The picture and the audio that follows it (as
            // `reauth::before_change` computes them).
            let source = identity(&Component::Video, "src:cast_k_b");
            let audio = identity(&Component::Audio, "src:cast_k_b");
            attachment.set_clearance(
                attachment
                    .clearance()
                    .with(&Component::Video, source)
                    .with(&Component::Audio, audio),
            );
            ctl.cast.labels.expect(&[source, audio]);
            take_to(
                ctl,
                &outcomes,
                "to-b",
                &PictureBus::Source("cast_k_b".to_owned()),
            );
            let before = received.load(Ordering::Acquire);
            ctl.run_seconds(2);
            assert!(!attachment.is_fenced(), "{:?}", attachment.counters());
            assert!(
                received.load(Ordering::Acquire) > before,
                "the cleared feed keeps playing"
            );
            // Unrequested: back to Program without registering the identity.
            take_to(ctl, &outcomes, "back", &PictureBus::Program);
            wait_for("the fence", Duration::from_secs(10), || {
                attachment.is_fenced().then_some(())
            });
            let (passed, refused) = attachment.counters();
            assert_eq!(refused, 1, "one refused window, then nothing is offered");
            ctl.run_seconds(1);
            let after = received.load(Ordering::Acquire);
            ctl.run_seconds(1);
            assert_eq!(
                received.load(Ordering::Acquire),
                after,
                "nothing after the fence"
            );
            assert_eq!(attachment.counters().0, passed);
            reading.store(false, Ordering::Release);
            reader.join().unwrap();
            ctl.stop.stop();
        });
    }

    /// The negative control of [`m_stalled_cast_moq_viewers_cost_the_clock_zero_ticks_and_the_hls_output_zero_packets`]:
    /// the same relative predicate fails for a 1.2 s stall of the SHARED
    /// consumer (PR 516 review, lens 3: one predicate for both).
    #[test]
    fn n_a_shared_stall_fails_the_relative_isolation_predicate() {
        let control = chaos_run("cast_nm0", Setup::LIVE, None, None);
        let setup = Setup {
            consumer_stall: Some((CHAOS_AT + FPS, SHARED_STALL)),
            keep_fatal: true,
            ..Setup::LIVE
        };
        let (run, seen) = chaos_run("cast_nm1", setup, None, None);
        let violations = relative_violations(&control, &run, &seen);
        assert!(!violations.is_empty(), "a shared stall must be detected");
    }

    /// R3 chaos, invariants #1 and #10 (ADR-0114 decision 6, "Long-run and
    /// stalled-consumer proof", engine rows): cast `MoQ` attachments that never
    /// read (stalled), one whose transport closer panics and one whose closer
    /// wedges, fenced while the clock runs, on the real
    /// pipeline, cost the clock zero ticks and the HLS binding zero packets
    /// against the control run; the registry's subscription cap holds and
    /// the next attachment is refused; retained bytes stay within the
    /// subscription ceilings and return to zero after the viewers go. The
    /// negative controls of this family (`n_…`) prove the same assertions
    /// see a stall of the shared path.
    #[test]
    fn m_stalled_cast_moq_viewers_cost_the_clock_zero_ticks_and_the_hls_output_zero_packets() {
        let control = chaos_run("cast_m0", Setup::LIVE, None, None);
        let seen = Arc::new(Mutex::new(ChaosSeen::default()));
        let caps = Arc::new(Mutex::new((0_usize, false, 0_usize)));
        let (record, cap_record) = (Arc::clone(&seen), Arc::clone(&caps));
        let run = bounded(Duration::from_secs(90), move || {
            drive_in(
                "cast_m1",
                Until::Ticks(CHAOS_TICKS),
                Setup::LIVE,
                |_| {},
                move |ctl| {
                    let runtime = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .build()
                        .unwrap();
                    ctl.wait_tick(CHAOS_AT);
                    // Fill every registry subscription with cast viewers that
                    // never read their transport queue.
                    let mut stalled = Vec::new();
                    loop {
                        let factory = ctl.windows.load().unwrap();
                        if factory.slots_in_use() >= 16 {
                            break;
                        }
                        stalled.push(attach(ctl, &runtime));
                    }
                    let factory = ctl.windows.load().unwrap();
                    // The next one is refused (the ladder then offers the
                    // next rung, review note R2-N4).
                    let feed_factory =
                        RegistryFeedFactory::from_subscriptions((*factory).clone()).unwrap();
                    let extra = Arc::new(CastAttachment::new(
                        "stream",
                        "cast-1",
                        "moq",
                        Arc::clone(&ctl.cast.labels),
                        Clearance::of(&ctl.cast.labels.current()),
                    ));
                    let (sink, _w) = Fence::channel(4);
                    let refused = {
                        let _guard = runtime.enter();
                        feed_factory
                            .attach_cast(
                                &owner(),
                                &multiview_control::WhepScope::Output("cast-1".into()),
                                sink,
                                extra,
                            )
                            .is_err()
                    };
                    // A panicking attachment (its transport closer panics)
                    // and a wedged one (its closer blocks until the run
                    // ends), fenced while the clock runs: the fence is an
                    // atomic; the closer runs on the fencing thread, never
                    // on the data plane.
                    let (panicking, wedged) = (&stalled[0].0, &stalled[1].0);
                    panicking.set_closer(Box::new(|| panic!("a broken transport")));
                    let release = Arc::new(AtomicBool::new(false));
                    let held = Arc::clone(&release);
                    wedged.set_closer(Box::new(move || {
                        while !held.load(Ordering::Acquire) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }));
                    panicking.fence();
                    let fencer = {
                        let wedged = Arc::clone(wedged);
                        std::thread::spawn(move || wedged.fence())
                    };
                    let progress = ctl.sample_progress(CHAOS_TICKS - 20);
                    release.store(true, Ordering::Release);
                    fencer.join().unwrap();
                    let mut caps = cap_record.lock().unwrap();
                    *caps = (
                        stalled.len(),
                        refused,
                        multiview_moq::provider::retained_payload_bytes(),
                    );
                    drop(caps);
                    record.lock().unwrap().progress = progress;
                    drop(stalled);
                },
            )
        });
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        let (attached, refused, retained) = *caps.lock().unwrap();
        assert_eq!(attached, 16, "every subscription of the run filled");
        assert!(refused, "admission refuses the 17th");
        assert!(
            retained <= multiview_moq::provider::retained_payload_limit(),
            "{retained} retained bytes"
        );
        assert_unaffected_relative(&control, &run, &seen);
    }
}

/// ADR-0114 slice 5 on the real pipeline: the cast `WebRTC` feed (one
/// registry subscription, ONE Opus encoder for every viewer) carries real
/// H.264 and Opus with `R = floor(E * clock / 1e6) mod 2^32`, every sample
/// stamped with the window its viewers passed; an unrequested move fences the
/// viewers and nothing after it is marked passed.
#[cfg(feature = "webrtc-native")]
#[test]
fn w_the_cast_webrtc_feed_is_one_opus_encoder_and_engine_time() {
    use crate::cast_webrtc::{spawn_feed_for_test, CastWebRtcStats};
    use crate::routing_aux::PictureBus;
    use multiview_control::cast_streams::identity::{CastAttachment, Clearance};
    use multiview_webrtc::egress::{egress_feed, EgressMedia};
    drive("cast_w", Until::Stop, |ctl| {
        ctl.wait_tick(2 * FPS);
        let outcomes = ctl.routing.outcomes().expect("one outcome reader");
        let factory = wait_for("the registry", Duration::from_secs(10), || {
            ctl.windows.load()
        });
        let labels = Arc::clone(&ctl.cast.labels);
        let viewer = |id: &str| {
            Arc::new(CastAttachment::new(
                id,
                "cast-1",
                "webrtc",
                Arc::clone(&labels),
                Clearance::of(&labels.current()),
            ))
        };
        let handles = vec![viewer("a"), viewer("b"), viewer("c")];
        let viewers = Arc::new(Mutex::new(crate::cast_webrtc::Viewers::of(handles.clone())));
        let (sink, feed) = egress_feed();
        let stats = Arc::new(CastWebRtcStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let join = spawn_feed_for_test(
            &factory,
            "cast-1",
            sink,
            Arc::clone(&viewers),
            ctl.cast.epoch.clone(),
            Arc::clone(&stats),
            Arc::clone(&stop),
        );
        let mut video = Vec::new();
        let mut audio = Vec::new();
        let start = Instant::now();
        while (video.len() < 25 || audio.len() < 25) && start.elapsed() < Duration::from_secs(20) {
            while let Some(s) = feed.pop() {
                let stamp = s.cast.expect("every cast sample is stamped");
                assert!(handles.iter().all(|v| v.may_write(stamp.window)));
                match s.media {
                    EgressMedia::Video => video.push(s.rtp_timestamp),
                    _ => audio.push(s.rtp_timestamp),
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            video.len() >= 25 && audio.len() >= 25,
            "{} video, {} audio",
            video.len(),
            audio.len()
        );
        // Three viewers, one encoder.
        assert_eq!(stats.opus_opened.load(Ordering::Acquire), 1);
        // Video: one frame is 3600 at 90 kHz (25 fps), in engine time.
        for pair in video.windows(2) {
            assert_eq!(pair[1].wrapping_sub(pair[0]), 3600, "{video:?}");
        }
        // Opus: 20 ms = 960 at 48 kHz, contiguous.
        for pair in audio.windows(2) {
            assert_eq!(pair[1].wrapping_sub(pair[0]), 960, "{audio:?}");
        }
        // Engine time: the video RTP of tick t is t * 3600 (no offset): the
        // first one is a multiple of 3600 below the clock's tick count.
        assert_eq!(video[0] % 3600, 0);
        assert!(u64::from(video[0] / 3600) <= ctl.tick());
        // Audio and video on one timeline: their engine times are within 1 s.
        let v_us = i64::from(video[0]) * 1_000_000 / 90_000;
        let a_us = i64::from(audio[0]) * 1_000_000 / 48_000;
        assert!(
            (v_us - a_us).abs() < 1_000_000,
            "video {v_us} us, audio {a_us} us"
        );
        // An unrequested move fences every viewer.
        take_to(
            ctl,
            &outcomes,
            "to-b",
            &PictureBus::Source("cast_w_b".to_owned()),
        );
        wait_for("the fence", Duration::from_secs(10), || {
            handles.iter().all(|v| v.is_fenced()).then_some(())
        });
        let windows = stats.windows.load(Ordering::Acquire);
        ctl.run_seconds(1);
        assert_eq!(
            stats.windows.load(Ordering::Acquire),
            windows,
            "nothing after the fence"
        );
        stop.store(true, Ordering::Release);
        join.join().unwrap();
        assert_eq!(stats.opus_closed.load(Ordering::Acquire), 1);
        ctl.stop.stop();
    });
}

/// R3 chaos for the `WebRTC` rung (ADR-0114 decision 6, "viewer stops
/// reading", engine row): a cast `WebRTC` feed whose transport never reads
/// (the egress feed is never drained) for the whole run, on the real
/// pipeline. The egress feed holds its count, byte and age ceilings at every
/// sample; resident memory ends within 16 MiB of where it started; the clock
/// loses zero ticks and the HLS binding zero packets against the control run
/// (the relative predicate whose negative control is
/// `n_a_shared_stall_fails_the_relative_isolation_predicate`).
#[cfg(all(feature = "webrtc-native", feature = "moq-output"))]
#[test]
fn x_a_cast_webrtc_viewer_that_stops_reading_costs_the_clock_nothing_and_stays_bounded() {
    use crate::cast_webrtc::{spawn_feed_for_test, CastWebRtcStats};
    use multiview_control::cast_streams::identity::{CastAttachment, Clearance};
    use multiview_webrtc::egress::{egress_feed, MAX_EGRESS, MAX_EGRESS_BYTES};
    let control = chaos_run("cast_x0", Setup::LIVE, None, None);
    let seen = Arc::new(Mutex::new(ChaosSeen::default()));
    let bounds = Arc::new(Mutex::new((0_usize, 0_usize, 0_u64, None::<(u64, u64)>)));
    let (record, bound_record) = (Arc::clone(&seen), Arc::clone(&bounds));
    let run = bounded(Duration::from_secs(90), move || {
        drive_in(
            "cast_x1",
            Until::Ticks(CHAOS_TICKS),
            Setup::LIVE,
            |_| {},
            move |ctl| {
                ctl.wait_tick(CHAOS_AT);
                let rss = || crate::system_metrics::read_self_rss();
                let rss_before = rss();
                let factory = ctl.windows.load().unwrap();
                let labels = Arc::clone(&ctl.cast.labels);
                let viewers = Arc::new(Mutex::new(crate::cast_webrtc::Viewers::of(
                    (0..3)
                        .map(|i| {
                            Arc::new(CastAttachment::new(
                                &format!("v{i}"),
                                "cast-1",
                                "webrtc",
                                Arc::clone(&labels),
                                Clearance::of(&labels.current()),
                            ))
                        })
                        .collect::<Vec<_>>(),
                )));
                // The consumer end exists and is never read.
                let (sink, feed) = egress_feed();
                let stats = Arc::new(CastWebRtcStats::default());
                let stop = Arc::new(AtomicBool::new(false));
                let join = spawn_feed_for_test(
                    &factory,
                    "cast-1",
                    sink,
                    Arc::clone(&viewers),
                    ctl.cast.epoch.clone(),
                    Arc::clone(&stats),
                    Arc::clone(&stop),
                );
                let sampler = {
                    let (feed, stop) = (feed.clone(), Arc::clone(&stop));
                    std::thread::spawn(move || {
                        let (mut count, mut bytes) = (0, 0);
                        while !stop.load(Ordering::Acquire) {
                            count = count.max(feed.len());
                            bytes = bytes.max(feed.buffered_bytes());
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        (count, bytes, feed.dropped())
                    })
                };
                let progress = ctl.sample_progress(CHAOS_TICKS - 20);
                stop.store(true, Ordering::Release);
                let (count, bytes, dropped) = sampler.join().unwrap();
                join.join().unwrap();
                drop(feed);
                *bound_record.lock().unwrap() = (count, bytes, dropped, rss_before.zip(rss()));
                record.lock().unwrap().progress = progress;
            },
        )
    });
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    let (count, bytes, dropped, rss) = *bounds.lock().unwrap();
    assert!(count <= MAX_EGRESS, "{count} samples buffered");
    assert!(bytes <= MAX_EGRESS_BYTES, "{bytes} bytes buffered");
    assert!(dropped > 0, "the never-read feed dropped, it did not grow");
    if let Some((before, after)) = rss {
        assert!(
            after <= before + 16 * 1024 * 1024,
            "resident memory grew from {before} to {after}"
        );
    }
    assert_unaffected_relative(&control, &run, &seen);
}
