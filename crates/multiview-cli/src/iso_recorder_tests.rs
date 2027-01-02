#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use multiview_config::recording::{DiskPolicy, RetentionPolicy, SegmentPolicy};
use std::process::Command;

#[test]
fn hevc_expiry_preserves_locks_other_files_and_newest() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("news");
    std::fs::create_dir(&folder).unwrap();
    let take = |name: &str, age: u64| {
        let path = folder.join(name);
        let file = std::fs::File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(age))
            .unwrap();
        path
    };
    let expired = take("news_1800000000000_20270101T000000Z_000001.mkv", 300);
    let locked = take("news_1800000000000_20270101T000100Z_000001.mkv", 240);
    std::fs::File::create(locked.with_extension("mkv.lock")).unwrap();
    let newest = take("news_1800000000000_20270101T000200Z_000001.mkv", 180);
    let other = take("personal.mkv", 360);
    prune_hevc(&folder, 120);
    assert!(!expired.exists());
    assert!(locked.exists() && newest.exists() && other.exists());
}

/// `seconds` of picture and two sound tracks as MPEG-TS that starts at `from`.
fn clip(path: &Path, seconds: u32, from: u32) {
    let made = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!("testsrc=size=160x120:rate=25:duration={seconds}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={seconds}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=880:duration={seconds}"))
        .args(["-map", "0", "-map", "1", "-map", "2"])
        .args(["-c:v", "mpeg2video", "-g", "25", "-c:a", "mp2"])
        .args(["-output_ts_offset", &from.to_string(), "-f", "mpegts"])
        .arg(path)
        .status()
        .expect("spawn ffmpeg");
    assert!(made.success());
}

fn settings(folder: &Path, seconds: u64, disk: DiskPolicy) -> IsoRecording {
    let mut settings: IsoRecording = serde_json::from_value(serde_json::json!({
        "segment": SegmentPolicy::new(seconds),
        "retention": RetentionPolicy::default(),
        "disk": disk,
    }))
    .unwrap();
    std::fs::create_dir_all(folder).unwrap();
    settings.location = Some(folder.display().to_string());
    settings
}

/// Read `clips` one after another, each as a connection of source `id`.
fn play(id: &str, clips: &[PathBuf]) {
    multiview_ffmpeg::decode::ensure_initialized().unwrap();
    for path in clips {
        let mut input = ffmpeg::format::input(path).unwrap();
        let video = input
            .streams()
            .best(ffmpeg::media::Type::Video)
            .map(|s| s.index());
        let mut connection = Connection::new(tap(id), &input, video);
        let mut packet = ffmpeg::codec::packet::Packet::empty();
        while packet.read(&mut input).is_ok() {
            connection.offer(&packet);
        }
    }
}

fn files(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The finished recordings among `names`.
fn videos(names: &[String]) -> Vec<&String> {
    let is_video = |name: &&String| Path::new(name).extension().is_some_and(|e| e == "mkv");
    names.iter().filter(is_video).collect()
}

fn probe(path: &Path, entries: &str) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", entries, "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("spawn ffprobe");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn a_source_is_recorded_with_all_its_sound_into_files_that_start_at_zero() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.ts");
    clip(&source, 10, 7_000);
    let root = dir.path().join("iso");
    let recorder = Recorder::start(
        "cam/1",
        dir.path(),
        &settings(&root, 4, DiskPolicy::new(1, 99)),
    )
    .unwrap();
    play("cam/1", &[source]);
    assert!(recorder.stop(), "the last file was finished");

    let folder = root.join(safe_name("cam/1"));
    let names = files(&folder);
    assert_eq!(videos(&names).len(), 3, "10 s in files of 4 s: {names:?}");
    let partial = |name: &&String| name.contains(".mkv.partial");
    assert_eq!(names.iter().filter(partial).count(), 0, "{names:?}");
    let mut pictures = 0;
    for name in videos(&names) {
        let path = folder.join(name);
        let kinds = probe(&path, "stream=codec_type");
        assert_eq!(
            kinds
                .split([',', '\n'])
                .filter(|kind| !kind.is_empty())
                .collect::<Vec<_>>(),
            ["video", "audio", "audio"]
        );
        let start: f64 = probe(&path, "format=start_time").trim().parse().unwrap();
        assert!(start.abs() < 0.1, "{name} starts at {start}");
        pictures += probe(&path, "packet=codec_type")
            .lines()
            .filter(|line| line.starts_with("video"))
            .count();

        // The checksum follows a moment after the file.
        let read = || -> serde_json::Value {
            let notes = std::fs::read(folder.join(format!("{name}.json"))).unwrap();
            serde_json::from_slice(&notes).unwrap()
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while read()["sha256"].is_null() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let notes = read();
        let bytes = std::fs::read(&path).unwrap();
        let sha256 = sha2::Sha256::digest(&bytes)
            .iter()
            .fold(String::new(), |out, byte| format!("{out}{byte:02x}"));
        assert_eq!(notes["sha256"], sha256);
        assert_eq!(notes["source"], "cam/1");
        // MPEG-TS counts 90,000 a second; the original time is kept in the notes.
        let first = notes["streams"][0]["first_timestamp"].as_i64().unwrap();
        assert!(first >= 7_000 * 90_000, "{first}");
    }
    assert_eq!(pictures, 250, "no picture is missing between the files");
}

#[test]
fn a_new_connection_and_a_clock_that_jumps_each_begin_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (dir.path().join("a.ts"), dir.path().join("b.ts"));
    clip(&first, 2, 7_000);
    clip(&second, 2, 10);
    let root = dir.path().join("iso");
    let recorder = Recorder::start(
        "jumps",
        dir.path(),
        &settings(&root, 60, DiskPolicy::new(1, 99)),
    )
    .unwrap();
    // One connection whose clock jumps in the middle, then a new connection.
    let mut joined = std::fs::read(&first).unwrap();
    joined.extend(std::fs::read(&second).unwrap());
    let spliced = dir.path().join("c.ts");
    std::fs::write(&spliced, joined).unwrap();
    play("jumps", &[spliced, second]);
    assert!(recorder.stop());
    let names = files(&root.join("jumps"));
    assert_eq!(videos(&names).len(), 3, "{names:?}");
}

#[test]
fn a_disk_without_room_gets_no_file_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.ts");
    clip(&source, 2, 0);
    let root = dir.path().join("iso");
    // More free space than any disk has.
    let disk = DiskPolicy::new(1 << 30, 99);
    let recorder = Recorder::start("full", dir.path(), &settings(&root, 60, disk)).unwrap();
    play("full", &[source]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while recorder.status().state != State::DiskFull && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let status = recorder.status();
    assert_eq!(status.state, State::DiskFull, "{status:?}");
    assert!(recorder.stop());
    assert_eq!(files(&root.join("full")), Vec::<String>::new());
}

#[test]
fn a_source_has_one_recording_at_a_time_and_none_costs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.ts");
    clip(&source, 1, 0);
    play("once", &[source]);
    let settings = settings(&dir.path().join("iso"), 60, DiskPolicy::new(1, 99));
    let recorder = Recorder::start("once", dir.path(), &settings).unwrap();
    assert!(Recorder::start("once", dir.path(), &settings).is_err());
    assert!(recorder.stop());
    assert!(Recorder::start("once", dir.path(), &settings)
        .unwrap()
        .stop());
}

/// A queue that is full loses packets up to the next key frame, and the reader never
/// waits.
/// A sound clock that goes back makes a write fail. The file up to there is finished.
#[test]
fn a_write_that_fails_ends_the_file_and_leaves_it_usable() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.ts");
    clip(&source, 6, 100);
    let root = dir.path().join("iso");
    let settings = settings(&root, 60, DiskPolicy::new(1, 99));
    let recorder = Recorder::start("fails", dir.path(), &settings).unwrap();
    let mut input = ffmpeg::format::input(&source).unwrap();
    let mut connection = Connection::new(tap("fails"), &input, Some(0));
    let mut packet = ffmpeg::codec::packet::Packet::empty();
    let mut sound = 0;
    while packet.read(&mut input).is_ok() {
        if packet.stream() == 1 {
            sound += 1;
            // Once, in the third second, 2 s back.
            if sound == 100 {
                packet.set_pts(packet.pts().map(|ts| ts - 180_000));
                packet.set_dts(packet.dts().map(|ts| ts - 180_000));
            }
        }
        connection.offer(&packet);
    }
    assert!(recorder.stop());
    let folder = root.join("fails");
    let names = files(&folder);
    assert_eq!(videos(&names).len(), 2, "{names:?}");
    // The notes may be on their way to get the checksum; a recording must not be.
    assert!(
        !names.iter().any(|n| n.ends_with(".mkv.partial")),
        "{names:?}"
    );
    let first = videos(&names)[0];
    let notes = std::fs::read_to_string(folder.join(format!("{first}.json"))).unwrap();
    assert!(notes.contains("ended_by_error"), "{notes}");
    // Only a file that got its end knows its length.
    let length: f64 = probe(&folder.join(first), "format=duration")
        .trim()
        .parse()
        .unwrap();
    assert!((1.0..5.0).contains(&length), "{length}");
    let status = recorder.status();
    assert_eq!(status.files, 2);
    assert!(status.last_error.unwrap().contains("write failed"));
}

/// A stop that was given up leaves the file incomplete, and nothing more is written.
#[test]
fn a_recording_that_was_given_up_names_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.ts");
    clip(&source, 2, 0);
    let root = dir.path().join("iso");
    let settings = settings(&root, 60, DiskPolicy::new(1, 99));
    let recorder = Recorder::start("given-up", dir.path(), &settings).unwrap();
    play("given-up", &[source]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while recorder.status().state != State::Recording {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    recorder.shared.abandoned.store(true, Ordering::Release);
    assert!(recorder.stop());
    let names = files(&root.join("given-up"));
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].ends_with(".partial"), "{names:?}");
    assert_eq!(recorder.status().files, 0);
}

#[test]
fn the_last_room_in_the_queue_is_taken_once() {
    let own = Arc::new(AtomicUsize::new(0));
    let first = Credit::take(&own, QUEUE_BYTES - 1).unwrap();
    assert!(Credit::take(&own, 2).is_none());
    assert_eq!(own.load(Ordering::Acquire), QUEUE_BYTES - 1, "given back");
    drop(first);
    assert_eq!(own.load(Ordering::Acquire), 0);
}

/// Give source `id` a writer that never takes anything from its queue of 20.
fn stand_still(id: &str) -> (Arc<Shared>, Receiver<Item>) {
    let tap = tap(id);
    let shared = Arc::new(Shared {
        encoder: Mutex::default(),
        state: Mutex::new((State::Waiting, None)),
        files: AtomicU64::new(0),
        bytes: AtomicU64::new(0),
        lost: AtomicU64::new(0),
        sound: AtomicU32::new(0),
        busy_since: AtomicU64::new(0),
        started: Instant::now(),
        stop: AtomicBool::new(false),
        ended: AtomicBool::new(false),
        abandoned: AtomicBool::new(false),
    });
    let (sender, items) = std::sync::mpsc::sync_channel(20);
    tap.feed.store(Some(Arc::new(Feed {
        generation: u64::MAX,
        sender,
        queued: Arc::default(),
        shared: Arc::clone(&shared),
    })));
    tap.armed.store(true, Ordering::Release);
    (shared, items)
}

fn go_on(id: &str) {
    let tap = tap(id);
    tap.armed.store(false, Ordering::Release);
    tap.feed.store(None);
}

#[test]
fn a_writer_that_stands_still_costs_packets_and_not_time() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.ts");
    clip(&source, 4, 0);
    let (shared, items) = stand_still("still");
    let started = Instant::now();
    play("still", &[source]);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(shared.lost.load(Ordering::Acquire) > 0);
    // What is queued is whole: a beginning and then packets, 20 in all.
    let queued: Vec<_> = items.try_iter().collect();
    assert_eq!(queued.len(), 20);
    assert!(matches!(queued.first(), Some(Item::Begin(_))));
    go_on("still");
}

#[test]
fn names_are_safe_and_never_shared() {
    assert_eq!(safe_name("news-1_a"), "news-1_a");
    for id in ["../../etc", "a/b", "a b", "ä", "", "a_b"] {
        let name = safe_name(id);
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
            "{name}"
        );
    }
    assert_ne!(safe_name("a/b"), safe_name("a b"));
    assert_ne!(safe_name("a/b"), safe_name("a_b"));
    assert_eq!(utc_stamp(0), "19700101T000000Z");
    assert_eq!(utc_stamp(1_798_258_500), "20261226T041500Z");
    assert_eq!(utc_stamp(1_709_164_799), "20240228T235959Z");
    assert_eq!(utc_stamp(1_709_164_800), "20240229T000000Z");
}

#[test]
fn a_recording_stays_inside_the_folder_of_the_server_and_follows_no_link() {
    let dir = tempfile::tempdir().unwrap();
    let (root, other) = (dir.path().join("root"), dir.path().join("other"));
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(&other).unwrap();
    let made = |chosen: Option<&Path>, id: &str| prepare_folder(&root, chosen, id);
    assert_eq!(made(None, "a").unwrap(), root.join("a"));
    assert_eq!(
        made(Some(&root.join("x/y")), "a").unwrap(),
        root.join("x/y/a")
    );
    for outside in [other.clone(), root.join("../other"), PathBuf::from("/")] {
        assert!(made(Some(&outside), "a").is_err(), "{}", outside.display());
    }
    // Links at every place: the source's folder, one above it, and the root.
    std::os::unix::fs::symlink(&other, root.join("b")).unwrap();
    assert!(made(None, "b").is_err());
    assert!(made(Some(&root.join("b/deep")), "a").is_err());
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&other, &link).unwrap();
    assert!(prepare_folder(&link, None, "a").is_err());
    assert_eq!(
        files(&other),
        Vec::<String>::new(),
        "nothing is made behind a link"
    );
    assert!(prepare_folder(&dir.path().join("missing"), None, "a").is_err());
}

/// Serve the file at `path` to everyone who connects.
fn serve(path: PathBuf) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("[::1]:0").unwrap();
    let url = format!("http://{}/live.ts", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut peer in listener.incoming().flatten() {
            let body = std::fs::read(&path).unwrap();
            std::thread::spawn(move || {
                let _ = peer.read(&mut [0_u8; 4096]);
                let head =
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n";
                let _ = peer.write_all(head.as_bytes());
                let _ = peer.write_all(&body);
            });
        }
    });
    url
}

/// The whole engine: a source on air is recorded, and neither the recording nor a
/// writer that stands still costs the output clock a tick. It does not count how many
/// of the pictures were new ones; see section 10 of the design.
#[tokio::test]
async fn the_output_clock_does_not_falter_while_a_source_on_air_is_recorded() {
    const TICKS: u64 = 75;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.ts");
    clip(&source, 4, 0);
    let url = serve(source);
    for (id, stands_still) in [("on-air", false), ("on-air-still", true)] {
        let config: multiview_config::MultiviewConfig = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "canvas": {"width": 320, "height": 180, "fps": "25/1", "pixel_format": "nv12",
                       "background": "#000000", "color": {"profile": "sdr-bt709-limited"}},
            "layout": {"kind": "grid", "columns": ["1fr"], "rows": ["1fr"], "areas": ["a"]},
            "sources": [{"id": id, "kind": "ts", "url": url}],
            "cells": [{"id": "cell", "area": "a", "source": {"input_id": id}}],
            "outputs": [{"kind": "hls", "path": dir.path().join(id).join("index.m3u8"),
                         "codec": "mpeg2video"}],
        }))
        .unwrap();
        let root = dir.path().join("recordings");
        let still = stands_still.then(|| stand_still(id));
        let recorder = (!stands_still).then(|| {
            Recorder::start(id, dir.path(), &settings(&root, 60, DiskPolicy::new(1, 99))).unwrap()
        });
        let mut pipeline = crate::pipeline::Pipeline::build(&config).unwrap();
        let report = pipeline.run_for(TICKS).await.unwrap();
        assert_eq!(report.frames, TICKS);
        assert!(!report.faltered);
        if let Some((shared, _items)) = still {
            assert!(
                shared.lost.load(Ordering::Acquire) > 0,
                "it never stood still"
            );
            go_on(id);
        }
        if let Some(recorder) = recorder {
            assert!(recorder.stop());
            let names = files(&root.join(id));
            assert!(!videos(&names).is_empty(), "{names:?}");
        }
    }
}

impl Recorder {
    /// A recording whose writer is at a disk that answers only when told to.
    pub(crate) fn start_stuck(id: &str) -> (Self, impl FnOnce()) {
        let tap = tap(id);
        tap.armed.store(true, Ordering::Release);
        let (shared, _) = stand_still(id);
        let (finished, done) = std::sync::mpsc::sync_channel(1);
        let recorder = Self {
            source: id.to_owned(),
            tap: Arc::clone(&tap),
            shared: Arc::clone(&shared),
            done: Mutex::new(done),
        };
        (recorder, move || {
            tap.armed.store(false, Ordering::Release);
            shared.ended.store(true, Ordering::Release);
            let _ = finished.try_send(());
        })
    }
}
