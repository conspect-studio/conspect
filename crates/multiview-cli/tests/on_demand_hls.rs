//! Native source-HLS encoder, wire and isolation regressions.
#![cfg(feature = "ffmpeg")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_audio::format::{AudioFormat, ChannelLayout};
use multiview_audio::store::AudioStore;
use multiview_cli::audio::AudioControlHandle;
use multiview_cli::live_sources::{shared_stores, SharedStores};
use multiview_cli::on_demand::{AudioRouteSlot, EncodeFactory};
use multiview_cli::run::SoftwareEngine;
use multiview_compositor::pipeline::{CanvasColor, Nv12Image};
use multiview_config::MultiviewConfig;
use multiview_core::time::MediaTime;
use multiview_engine::{CooperativePacer, ManualTimeSource};
use multiview_ffmpeg::Demuxer;
use multiview_framestore::{SwapCell, TileStore};
use multiview_output::hls::on_demand::{
    router, ManagerOptions, PublicationGate, SessionFactory, SessionHandle, SessionLimits,
    SessionManager, PLAYLIST,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// These tests count this process's threads and encode in real time, so they
/// take turns.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Output ticks the chaos test demands while under attack.
const TICKS: u64 = 1500;
const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
/// One frame at 25 fps on the 90 kHz MPEG-TS clock.
const PTS_STEP: i64 = 3600;

/// A frame store with a producer publishing changing frames until dropped.
struct Producer {
    stores: SharedStores,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Producer {
    fn start(ids: &[&str]) -> Self {
        let tiles: HashMap<String, Arc<TileStore<Nv12Image>>> = ids
            .iter()
            .map(|id| ((*id).to_owned(), Arc::new(TileStore::with_defaults(*id))))
            .collect();
        let writers: Vec<_> = tiles.values().cloned().collect();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let color = CanvasColor::default().output_tag();
            let mut luma: u8 = 16;
            let mut nanos: i64 = 0;
            while !flag.load(Ordering::Acquire) {
                luma = if luma >= 235 { 16 } else { luma + 1 };
                nanos += 40_000_000;
                let frame = Nv12Image::solid(WIDTH, HEIGHT, luma, 128, 128, color).unwrap();
                let frame = Arc::new(frame);
                for writer in &writers {
                    writer.publish_arc(Arc::clone(&frame), MediaTime::from_nanos(nanos));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        Self {
            stores: shared_stores(tiles),
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Producer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn empty_audio() -> AudioRouteSlot {
    Arc::new(SwapCell::empty())
}

fn tone_audio(id: &str) -> AudioRouteSlot {
    let format = AudioFormat::new(AudioFormat::CANONICAL_RATE, ChannelLayout::Stereo);
    let store = Arc::new(AudioStore::line_up_tone(format));
    let handle =
        AudioControlHandle::from_sources(HashMap::from([(id.to_owned(), store)]), HashMap::new());
    let slot: AudioRouteSlot = Arc::new(SwapCell::empty());
    slot.store(Some(Arc::new(handle)));
    slot
}

struct OneSource(&'static str, SessionLimits);

impl PublicationGate for OneSource {
    fn check(&self, source_id: &str) -> Option<SessionLimits> {
        (source_id == self.0).then(|| self.1.clone())
    }
}

fn limits() -> SessionLimits {
    SessionLimits {
        hardware_allowed: false,
        segment_seconds: 1,
        window_segments: 3,
        first_segment_timeout: Duration::from_secs(8),
        ..SessionLimits::default()
    }
}

fn fast_options() -> ManagerOptions {
    ManagerOptions {
        poll: Duration::from_millis(10),
        stall_timeout: Duration::from_millis(300),
        stop_timeout: Duration::from_millis(200),
        restart_backoff: Duration::from_millis(10),
        viewer_window: Duration::from_secs(30),
    }
}

fn manager_over(
    dir: &Path,
    stores: &SharedStores,
    audio: AudioRouteSlot,
    id: &'static str,
    limits: SessionLimits,
) -> SessionManager {
    SessionManager::new(
        dir,
        Arc::new(EncodeFactory::new(stores.clone(), audio, false)),
        Arc::new(OneSource(id, limits)),
        Box::new(|_| {}),
        ManagerOptions::default(),
    )
    .unwrap()
}

async fn serve(manager: &SessionManager) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(manager.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

fn private_root(dir: &Path) -> std::path::PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .unwrap()
}

async fn wait_ready(manager: &SessionManager, id: &str, parent: &Path) -> std::path::PathBuf {
    let addr = serve(manager).await;
    let (status, _, bytes) = http_get(addr, &format!("/{id}/index.m3u8")).await;
    assert_eq!(status, 200, "{:?}", manager.sessions());
    let playlist = String::from_utf8(bytes).unwrap();
    let name = playlist
        .lines()
        .find(|line| Path::new(line).extension().is_some_and(|e| e == "ts"))
        .unwrap();
    let (status, _, media) = http_get(addr, &format!("/{id}/{name}")).await;
    assert_eq!(status, 200, "{name}");
    assert_eq!(media.first(), Some(&0x47));
    assert_eq!(media.len() % 188, 0);
    std::fs::read_dir(parent)
        .unwrap()
        .flatten()
        .flat_map(|e| std::fs::read_dir(e.path()).unwrap().flatten())
        .map(|e| e.path())
        .find(|p| p.join(name).is_file())
        .unwrap()
}

/// `(stream index, pts, is video)` of every packet of the listed segments.
fn packets(dir: &Path) -> Vec<(bool, i64)> {
    let text = std::fs::read_to_string(dir.join(PLAYLIST)).unwrap();
    let mut out = Vec::new();
    for name in text.lines().filter(|line| !line.starts_with('#')) {
        let mut demuxer = Demuxer::open(&dir.join(name)).unwrap();
        let video = demuxer
            .best_stream(multiview_ffmpeg::MediaKind::Video)
            .unwrap();
        while let Some(packet) = demuxer.read_packet().unwrap() {
            out.push((packet.stream_index == video, packet.pts().unwrap()));
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_pts_steps_exactly_across_a_session() {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let producer = Producer::start(&["clock"]);
    let limits = limits();
    let manager = manager_over(
        dir.path(),
        &producer.stores,
        empty_audio(),
        "clock",
        limits.clone(),
    );
    let session = wait_ready(&manager, "clock", dir.path()).await;
    // Long enough to fill the listed window and the retired window, watching
    // the file count the whole way. The peak is mid-publish: three listed,
    // three retired, the segment just closed, the playlist and its temp file.
    let bound = 3 + 3 + 1 + 1 + 1;
    let mut most = 0;
    let until = Instant::now() + Duration::from_secs(9);
    while Instant::now() < until {
        let files = std::fs::read_dir(&session).unwrap().count();
        most = most.max(files);
        assert!(files <= bound, "{files} files in the session");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(most >= bound - 1, "the window never filled: {most} files");
    assert!(manager.is_ready("clock"));
    let video: Vec<i64> = packets(&session)
        .into_iter()
        .filter_map(|(is_video, pts)| is_video.then_some(pts))
        .collect();
    assert!(video.len() >= 50, "{} packets", video.len());
    let dropped = manager.sessions()[0].frames_dropped;
    for pair in video.windows(2) {
        let step = pair[1] - pair[0];
        if dropped == 0 {
            assert_eq!(step, PTS_STEP, "{pair:?}");
        } else {
            assert!(step > 0 && step % PTS_STEP == 0, "{pair:?}");
        }
    }
    let snapshot = &manager.sessions()[0];
    assert_eq!(snapshot.encoder.as_deref(), Some(expected_encoder()));
    assert!(snapshot.bytes > 0 && snapshot.frames_encoded >= 50);
    manager.shutdown(Duration::from_secs(5));
    assert_eq!(
        std::fs::read_dir(private_root(dir.path())).unwrap().count(),
        0
    );
}

/// What this build's software path opens.
fn expected_encoder() -> &'static str {
    if cfg!(feature = "gpl-codecs") {
        "libx264"
    } else {
        "mpeg2video"
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_with_audio_gets_a_muxed_audio_stream_and_one_without_does_not() {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let producer = Producer::start(&["bars", "clock"]);
    let limits = limits();
    let with = manager_over(
        dir.path(),
        &producer.stores,
        tone_audio("bars"),
        "bars",
        limits.clone(),
    );
    let session = wait_ready(&with, "bars", dir.path()).await;
    assert!(
        packets(&session).iter().any(|(is_video, _)| !is_video),
        "no audio packets"
    );
    with.shutdown(Duration::from_secs(5));

    let without = manager_over(
        dir.path(),
        &producer.stores,
        tone_audio("bars"),
        "clock",
        limits.clone(),
    );
    let session = wait_ready(&without, "clock", dir.path()).await;
    let all = packets(&session);
    assert!(!all.is_empty() && all.iter().all(|(is_video, _)| *is_video));
    without.shutdown(Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_with_no_frames_at_all_still_publishes() {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let stores = shared_stores(HashMap::new());
    let limits = limits();
    let manager = manager_over(
        dir.path(),
        &stores,
        empty_audio(),
        "audio-only",
        limits.clone(),
    );
    let session = wait_ready(&manager, "audio-only", dir.path()).await;
    assert!(session.join(PLAYLIST).is_file());
    manager.shutdown(Duration::from_secs(5));
}

async fn http_get(addr: std::net::SocketAddr, path: &str) -> (u16, String, Vec<u8>) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: mv.example.test\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, head, raw[split + 4..].to_vec())
}

/// How many on-demand threads this process has (Linux only; zero elsewhere).
fn on_demand_threads() -> usize {
    std::fs::read_dir("/proc/self/task").map_or(0, |tasks| {
        tasks
            .flatten()
            .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
            .filter(|name| name.starts_with("on-demand-"))
            .count()
    })
}

/// The hostile sessions: wedged in the encoder ignoring cancel, or failing,
/// beside a real encode reading the engine's own frame stores.
struct Hostile {
    release: AtomicBool,
    started: AtomicUsize,
    real: EncodeFactory,
}

impl SessionFactory for Hostile {
    fn run(&self, session: &SessionHandle) -> Result<(), String> {
        if session.source_id() == "in_a" {
            return self.real.run(session);
        }
        if session.source_id() == "wedged" {
            while !self.release.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            return Ok(());
        }
        self.started.fetch_add(1, Ordering::AcqRel);
        Err("encoder fault".to_owned())
    }
}

struct Everything(SessionLimits);

impl PublicationGate for Everything {
    fn check(&self, _source_id: &str) -> Option<SessionLimits> {
        Some(self.0.clone())
    }
}

fn engine_config() -> MultiviewConfig {
    let text = r##"schema_version = 1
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
id = "in_a"
kind = "test"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "in_a"
"##;
    MultiviewConfig::load_from_toml(text).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hostile_sessions_cannot_stall_the_output_clock() {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    // The same engine the binary drives, free-running under a cooperative pacer.
    let mut engine = SoftwareEngine::build(&engine_config()).unwrap();
    let hostile = Arc::new(Hostile {
        release: AtomicBool::new(false),
        started: AtomicUsize::new(0),
        real: EncodeFactory::new(shared_stores(engine.preview_stores()), empty_audio(), false),
    });
    let wanted = SessionLimits {
        max_sessions: 3,
        first_segment_timeout: Duration::from_millis(20),
        ..limits()
    };
    let factory: Arc<dyn SessionFactory> = hostile.clone();
    let manager = SessionManager::new(
        dir.path(),
        factory,
        Arc::new(Everything(wanted.clone())),
        Box::new(|_| {}),
        fast_options(),
    )
    .unwrap();
    let addr = serve(&manager).await;
    let clock = Arc::new(ManualTimeSource::new());
    let run = tokio::spawn(async move {
        engine
            .run_for(clock, CooperativePacer, TICKS)
            .await
            .unwrap()
    });
    // Hammer the manager the whole time: a wedged encoder plus a failing one.
    let attack = manager.clone();
    let hammer = tokio::spawn(async move {
        while !run.is_finished() {
            let _ = tokio::join!(
                http_get(addr, "/wedged/index.m3u8"),
                http_get(addr, "/failing/index.m3u8"),
                http_get(addr, "/in_a/index.m3u8")
            );
            let _ = attack.sessions();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        run.await.unwrap()
    });
    let report = tokio::time::timeout(Duration::from_secs(120), hammer)
        .await
        .expect("the output clock stalled")
        .unwrap();
    assert_eq!(report.ticks, TICKS);
    assert_eq!(report.frames, TICKS);
    assert!(!report.faltered, "{report:?}");
    assert!(
        hostile.started.load(Ordering::Acquire) > 0,
        "attack never ran"
    );

    // The wedged worker holds its slot, and is released without any help.
    hostile.release.store(true, Ordering::Release);
    manager.shutdown(Duration::from_secs(5));
    assert_eq!(manager.live_sessions(), 0);
    assert_eq!(
        std::fs::read_dir(private_root(dir.path())).unwrap().count(),
        0
    );
    // A worker is accounted for just before its thread is gone.
    let deadline = Instant::now() + Duration::from_secs(5);
    while on_demand_threads() != 0 {
        assert!(Instant::now() < deadline, "threads left behind");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rapid_start_stop_cycles_leave_nothing_behind() {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let producer = Producer::start(&["clock"]);
    let wanted = SessionLimits {
        idle_timeout: Duration::from_millis(30),
        first_segment_timeout: Duration::from_millis(10),
        ..limits()
    };
    let manager = SessionManager::new(
        dir.path(),
        Arc::new(EncodeFactory::new(
            producer.stores.clone(),
            empty_audio(),
            false,
        )),
        Arc::new(OneSource("clock", wanted.clone())),
        Box::new(|_| {}),
        fast_options(),
    )
    .unwrap();
    let addr = serve(&manager).await;
    for _ in 0..40 {
        assert_eq!(http_get(addr, "/clock/index.m3u8").await.0, 503);
        let deadline = Instant::now() + Duration::from_secs(10);
        while manager.live_sessions() != 0 {
            assert!(Instant::now() < deadline, "{:?}", manager.sessions());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while on_demand_threads() != 0 {
        assert!(Instant::now() < deadline, "threads left behind");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let root = private_root(dir.path());
    assert_eq!(std::fs::read_dir(&root).map_or(0, Iterator::count), 0);
    assert_eq!(manager.live_sessions(), 0);
    let _ = router(manager);
}

struct Demand(Arc<AtomicUsize>);
struct Lease(Arc<AtomicUsize>);
impl multiview_control::SourceDemandLease for Lease {}
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
impl multiview_control::SourceDemandProvider for Demand {
    fn status(&self, _: &str) -> multiview_control::SourceDemandView {
        panic!("unexpected status")
    }
    fn active(&self) -> Vec<multiview_control::SourceDemandView> {
        Vec::new()
    }
    fn preview_lease(
        &self,
        _: &str,
        _: &str,
    ) -> Option<Box<dyn multiview_control::SourceDemandLease>> {
        panic!("preview is video-only")
    }
    fn touch_preview(&self, _: &str) -> Option<multiview_control::SourceDemandPhase> {
        None
    }
    fn session_lease(
        &self,
        id: &str,
        _: &str,
    ) -> Option<Box<dyn multiview_control::SourceDemandLease>> {
        if id != "clock" {
            return None;
        }
        self.0.fetch_add(1, Ordering::SeqCst);
        Some(Box::new(Lease(self.0.clone())))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_worker_holds_one_demand_lease_until_retirement() {
    let _serial = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let producer = Producer::start(&["clock"]);
    let held = Arc::new(AtomicUsize::new(0));
    let factory = EncodeFactory::new(producer.stores.clone(), tone_audio("clock"), false)
        .with_demand(Arc::new(Demand(held.clone())));
    let manager = SessionManager::new(
        dir.path(),
        Arc::new(factory),
        Arc::new(Everything(limits())),
        Box::new(|_| {}),
        ManagerOptions::default(),
    )
    .unwrap();
    let addr = serve(&manager).await;
    assert_eq!(http_get(addr, "/missing/index.m3u8").await.0, 503);
    assert_eq!(held.load(Ordering::SeqCst), 0);
    let (first, second) = tokio::join!(
        http_get(addr, "/clock/index.m3u8"),
        http_get(addr, "/clock/index.m3u8")
    );
    assert_eq!((first.0, second.0), (200, 200));
    assert_eq!(held.load(Ordering::SeqCst), 1);
    manager.shutdown(Duration::from_secs(5));
    assert_eq!(held.load(Ordering::SeqCst), 0);
}
