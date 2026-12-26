//! ADR-0111 C1: cast stream tokens over HTTP against a fake cast engine and a
//! fake output routing seam: token shape and storage, expiry, revocation,
//! caps, BOLA on every id, feed selection and the output lifecycle, the
//! public media/report routes and the receiver app.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::needless_pass_by_value
)]

mod support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use multiview_config::{MultiviewConfig, StartMode};
use multiview_control::auth::{ApiKeyStore, Principal, Role};
use multiview_control::cast_engine::{CastClock, CastEngine, CastEngineError, CastOutputStatus};
use multiview_control::cast_streams::CastStreams;
use multiview_control::output_routing::{
    AudioPlanCost, OutputLive, OutputOutcome, OutputRouting, OutputTakeRequest, PlanCost,
    PlanRefusal, RoutedAudio, RoutedFeed, RoutingLive, SubtitleTakeError, SubtitleTakeRequest,
    TakeSubmitError,
};
use multiview_control::{
    boot_model::BootModel, command_bus, AppState, EngineStateSnapshot, InMemoryRepository,
};
use multiview_engine::EnginePublisher;
use multiview_events::Event;
use support::{body_bytes, body_json, send, ADMIN_TOKEN, OPERATOR_TOKEN, VIEWER_TOKEN};

const DOC: &str = r##"
schema_version = 1
[canvas]
width = 640
height = 360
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
id = "a"
kind = "test"
[[sources]]
id = "secret-cam"
kind = "test"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "a"
[[outputs]]
kind = "cast"
id = "cast-1"
codec = "h264"
[[outputs]]
kind = "cast"
id = "cast-2"
codec = "h264"
"##;

/// Operator confined to output-0 (cast-1) and source `a`, with Program.
const SCOPED: &str = "cs-scoped.cs-scoped-secret";
/// Operator confined to output-1 (cast-2) and source `a`, no Program scope.
const SCOPED_B: &str = "cs-other.cs-other-secret";
/// A second unrestricted operator.
const OPERATOR_2: &str = "cs-op2.cs-op2-secret";
/// A third unrestricted operator.
const FRESH: &str = "cs-fresh.cs-fresh-secret";

fn keys() -> ApiKeyStore {
    let mut keys = support::seeded_keys();
    let scoped = |id: &str, objects: &[&str], outputs: &[&str]| Principal {
        key_id: id.to_owned(),
        role: Role::Operator,
        scoped_object_ids: Some(objects.iter().map(|s| (*s).to_owned()).collect()),
        scoped_output_ids: Some(outputs.iter().map(|s| (*s).to_owned()).collect()),
        scoped_discovery_domains: None,
    };
    keys.register(
        "cs-scoped",
        "cs-scoped-secret",
        scoped(
            "cs-scoped",
            &["output-0", "a", "me1"],
            &["output-0", "program:main"],
        ),
    );
    keys.register(
        "cs-other",
        "cs-other-secret",
        scoped("cs-other", &["output-1", "a"], &["output-1"]),
    );
    for id in ["cs-op2", "cs-fresh"] {
        keys.register(
            id,
            &format!("{id}-secret"),
            Principal {
                key_id: id.to_owned(),
                role: Role::Operator,
                scoped_object_ids: None,
                scoped_output_ids: None,
                scoped_discovery_domains: None,
            },
        );
    }
    keys
}

/// A fake cast engine over real directories.
struct FakeCast {
    dirs: HashMap<String, PathBuf>,
    state: Mutex<HashMap<String, (bool, u64)>>,
    activations: Mutex<Vec<(String, bool)>>,
    deactivations: Mutex<Vec<String>>,
    error: Mutex<Option<String>>,
    /// The epoch pair `clock()` answers (`None`: no validated epoch).
    clock: Mutex<Option<CastClock>>,
    /// Video segments an active output reports (default 9).
    segments: Mutex<HashMap<String, u64>>,
    /// The engine status is unavailable (no outputs reported).
    hidden: std::sync::atomic::AtomicBool,
    /// The outputs report `disabled` (#418 review r7).
    disabled: std::sync::atomic::AtomicBool,
    /// Per output: the engine's content labels (ADR-0114 decision 5.4).
    labels: HashMap<String, Arc<multiview_control::cast_streams::identity::OutputLabels>>,
}

impl FakeCast {
    /// Set the video segments an active `id` reports.
    fn set_segments(&self, id: &str, n: u64) {
        self.segments.lock().unwrap().insert(id.to_owned(), n);
    }
    /// Move active `id` to file generation `generation` (a new packager).
    fn set_generation(&self, id: &str, generation: u64) {
        self.state
            .lock()
            .unwrap()
            .insert(id.to_owned(), (true, generation));
    }
}

impl CastEngine for FakeCast {
    fn outputs(&self) -> Vec<CastOutputStatus> {
        if self.hidden.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let segments = self.segments.lock().unwrap().clone();
        let state = self.state.lock().unwrap();
        let error = self.error.lock().unwrap().clone();
        ["cast-1", "cast-2"]
            .iter()
            .map(|id| {
                let (active, generation) = state.get(*id).copied().unwrap_or((false, 0));
                CastOutputStatus {
                    id: (*id).to_owned(),
                    dir: self.dirs[*id].clone(),
                    active,
                    ready: active,
                    generation,
                    video_segments: if active {
                        segments.get(*id).copied().unwrap_or(9)
                    } else {
                        0
                    },
                    dropped_packets: 0,
                    last_error: error.clone(),
                    disabled: self.disabled.load(Ordering::SeqCst),
                    width: 640,
                    height: 360,
                    fps_num: 25,
                    fps_den: 1,
                }
            })
            .collect()
    }
    fn activate(&self, id: &str, preroll: bool) -> Result<u64, CastEngineError> {
        if let Some(e) = self.error.lock().unwrap().clone() {
            return Err(CastEngineError::Unavailable(e));
        }
        self.activations
            .lock()
            .unwrap()
            .push((id.to_owned(), preroll));
        // Idempotent while active: the running generation.
        let mut state = self.state.lock().unwrap();
        let entry = state.entry(id.to_owned()).or_insert((false, 0));
        if !entry.0 {
            *entry = (true, 1);
        }
        Ok(entry.1)
    }
    fn deactivate(&self, id: &str) -> Result<(), CastEngineError> {
        self.deactivations.lock().unwrap().push(id.to_owned());
        self.state.lock().unwrap().insert(id.to_owned(), (false, 0));
        Ok(())
    }
    fn clock(&self, _id: &str, _wall_now_unix_ns: i64) -> Option<CastClock> {
        *self.clock.lock().unwrap()
    }
    fn labels(
        &self,
        id: &str,
    ) -> Option<Arc<multiview_control::cast_streams::identity::OutputLabels>> {
        self.labels.get(id).cloned()
    }
}

/// A fake routing seam: a take applies at once (readback + `applied`
/// outcome) unless `refuse` names an outcome.
struct FakeRouting {
    live: Mutex<RoutingLive>,
    takes: Mutex<Vec<OutputTakeRequest>>,
    refuse: Mutex<Option<String>>,
    /// How takes behave while the feed has no routed picture (#745).
    slow: Mutex<Option<SlowFeed>>,
    /// Run inside each cast take to a feed, before its outcome, with how many
    /// there were: what happens "meanwhile" needs no delays.
    on_cast_take: CastTakeHook,
    /// Outcomes do not say which feed they are about.
    feedless: std::sync::atomic::AtomicBool,
    /// The engine publishes no readback.
    blind: std::sync::atomic::AtomicBool,
    no_encoder: Mutex<bool>,
    /// The plan answers this refusal (a DSK defined refuses Clean, K2a).
    plan_refusal: Mutex<Option<PlanRefusal>>,
    tx: SyncSender<OutputOutcome>,
    rx: Mutex<Option<Receiver<OutputOutcome>>>,
    /// The live subtitle route table per output (#418).
    subtitles: Mutex<HashMap<String, Vec<Option<String>>>>,
    /// Run inside a subtitle take, before the table is swapped.
    on_subtitle_take: SubtitleHook,
}

/// A feed that is slow to produce its first routed picture: the engine holds
/// each take for `hold`, then refuses it `refused:feed-not-fresh`; a take
/// that is held when the feed becomes fresh applies.
#[derive(Clone, Copy)]
struct SlowFeed {
    /// The engine's prime deadline (50 ticks; about 1.7 s in production).
    hold: Duration,
    /// When the feed has a picture (`None`: never).
    fresh_at: Option<std::time::Instant>,
}

type CastTakeHook = Mutex<Option<Box<dyn Fn(&FakeRouting, usize) + Send + Sync>>>;

type SubtitleHook = Mutex<Option<Box<dyn Fn() + Send + Sync>>>;

impl FakeRouting {
    fn new() -> Arc<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel(64);
        let mut live = RoutingLive::default();
        for id in ["cast-1", "cast-2"] {
            live.outputs.insert(
                id.to_owned(),
                OutputLive {
                    cells: multiview_control::output_routing::CellOwners::default(),
                    bus: "program".to_owned(),
                    since_tick: 0,
                    pending: None,
                    degraded: false,
                    audio: None,
                    pending_audio: None,
                    private_audio: false,
                    audio_outgoing: Vec::new(),
                    audio_silenced: None,
                },
            );
        }
        Arc::new(Self {
            live: Mutex::new(live),
            takes: Mutex::new(Vec::new()),
            refuse: Mutex::new(None),
            slow: Mutex::new(None),
            on_cast_take: Mutex::new(None),
            feedless: std::sync::atomic::AtomicBool::new(false),
            blind: std::sync::atomic::AtomicBool::new(false),
            no_encoder: Mutex::new(false),
            plan_refusal: Mutex::new(None),
            tx,
            rx: Mutex::new(Some(rx)),
            subtitles: Mutex::new(HashMap::new()),
            on_subtitle_take: Mutex::new(None),
        })
    }
    fn takes(&self) -> Vec<OutputTakeRequest> {
        self.takes.lock().unwrap().clone()
    }
    /// Takes from now on are to a [`SlowFeed`].
    fn slow_feed(&self, hold: Duration, fresh_after: Option<Duration>) {
        *self.slow.lock().unwrap() = Some(SlowFeed {
            hold,
            fresh_at: fresh_after.map(|d| std::time::Instant::now() + d),
        });
    }
    /// What cast-1 shows, and the bus a take in progress moves it to.
    fn show(&self, bus: &str, pending: Option<&str>) {
        let mut live = self.live.lock().unwrap();
        let output = live.outputs.get_mut("cast-1").unwrap();
        bus.clone_into(&mut output.bus);
        output.pending = pending.map(|bus| (bus.to_owned(), 0));
    }
    fn bus(&self, id: &str) -> String {
        self.live.lock().unwrap().outputs[id].bus.clone()
    }
}

/// A take of the cast API to a feed (not its take back to Program).
fn is_cast_feed_take(take: &OutputTakeRequest) -> bool {
    take.operation_id.starts_with("cast:") && take.video != Some(RoutedFeed::Program)
}

impl OutputRouting for FakeRouting {
    fn plan(&self, _output: &str, _feed: &RoutedFeed) -> Result<PlanCost, PlanRefusal> {
        if let Some(refusal) = *self.plan_refusal.lock().unwrap() {
            return Err(refusal);
        }
        let needs_encoder = *self.no_encoder.lock().unwrap();
        Ok(PlanCost {
            needs_encoder,
            sessions_in_use: 4,
            sessions_max: None,
            encoder_full: needs_encoder,
            needs_aux_canvas: false,
        })
    }
    fn plan_audio(
        &self,
        _o: &str,
        _v: Option<&RoutedFeed>,
        _a: Option<&RoutedAudio>,
    ) -> Result<AudioPlanCost, PlanRefusal> {
        Ok(AudioPlanCost::default())
    }
    fn try_take(&self, take: OutputTakeRequest) -> Result<(), TakeSubmitError> {
        self.takes.lock().unwrap().push(take.clone());
        if is_cast_feed_take(&take) {
            let takes = self.takes();
            let count = takes.iter().filter(|t| is_cast_feed_take(t)).count();
            if let Some(hook) = self.on_cast_take.lock().unwrap().as_ref() {
                hook(self, count);
            }
        }
        let slow = *self.slow.lock().unwrap();
        if let Some(slow) = slow.filter(|_| take.video != Some(RoutedFeed::Program)) {
            let now = std::time::Instant::now();
            let fresh = slow.fresh_at.map(|at| at.max(now));
            let (at, outcome) = match fresh.filter(|at| *at < now + slow.hold) {
                Some(at) => (at, "applied"),
                None => (now + slow.hold, "refused:feed-not-fresh"),
            };
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                std::thread::sleep(at.saturating_duration_since(std::time::Instant::now()));
                let _ = tx.send(OutputOutcome {
                    operation_id: take.operation_id,
                    output: take.output,
                    tick: 1,
                    outcome: outcome.to_owned(),
                    feed: take.video,
                    audio: None,
                });
            });
            return Ok(());
        }
        let refused = self.refuse.lock().unwrap().clone();
        let outcome = if let Some(r) = refused {
            r
        } else {
            {
                let bus = take.video.as_ref().unwrap().bus_name();
                self.live
                    .lock()
                    .unwrap()
                    .outputs
                    .get_mut(&take.output)
                    .unwrap()
                    .bus = bus;
                "applied".to_owned()
            }
        };
        let _ = self.tx.send(OutputOutcome {
            operation_id: take.operation_id,
            output: take.output,
            tick: 1,
            outcome,
            feed: take.video.filter(|_| !self.feedless.load(Ordering::SeqCst)),
            audio: None,
        });
        Ok(())
    }
    fn snapshot(&self) -> Option<RoutingLive> {
        if self.blind.load(Ordering::SeqCst) {
            return None;
        }
        Some(self.live.lock().unwrap().clone())
    }
    fn try_take_subtitles(&self, take: SubtitleTakeRequest) -> Result<u64, SubtitleTakeError> {
        if let Some(hook) = self.on_subtitle_take.lock().unwrap().as_ref() {
            hook();
        }
        let mut tables = self.subtitles.lock().unwrap();
        let Some(table) = tables.get_mut(&take.output) else {
            return Err(SubtitleTakeError::NotInRun);
        };
        for (slot, source) in take.slots {
            table[slot] = source;
        }
        Ok(1)
    }
    fn subtitle_routes(&self, output: &str) -> Option<Vec<Option<String>>> {
        self.subtitles.lock().unwrap().get(output).cloned()
    }
    fn subscribe_outcomes(&self) -> Option<Receiver<OutputOutcome>> {
        self.rx.lock().unwrap().take()
    }
}

struct Rig {
    router: axum::Router,
    cast: Arc<FakeCast>,
    routing: Arc<FakeRouting>,
    now: Arc<AtomicU64>,
    state: AppState,
    dir: tempfile::TempDir,
}

impl Rig {
    fn advance(&self, d: Duration) {
        self.now
            .fetch_add(u64::try_from(d.as_millis()).unwrap(), Ordering::SeqCst);
    }
}

fn write_stream(dir: &Path, tag: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("master.m3u8"), format!("#EXTM3U\n#{tag}\n")).unwrap();
    std::fs::write(dir.join("seg-v-1-0.m4s"), vec![7u8; 1000]).unwrap();
    std::fs::write(dir.join("init-v-1-0.mp4"), b"init").unwrap();
}

fn rig() -> Rig {
    rig_with(|state| state)
}

/// [`rig`] with the `AppState` adjusted by `adjust` (e.g. JWT enabled).
fn rig_with(adjust: impl FnOnce(AppState) -> AppState) -> Rig {
    rig_doc(DOC, adjust)
}

/// [`rig_with`] over the configuration `doc`.
fn rig_doc(doc: &str, adjust: impl FnOnce(AppState) -> AppState) -> Rig {
    rig_mode(doc, Mode::Modeled, adjust)
}

/// How the rig's control plane is bound to the run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// A config-file run: the start document and a boot model.
    Modeled,
    /// A store-only run (no boot model) given its start document.
    StoreOnly,
    /// A store-only run with no start document at all (no run view).
    Bare,
}

/// [`rig_doc`] in `mode`.
fn rig_mode(doc: &str, mode: Mode, adjust: impl FnOnce(AppState) -> AppState) -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let mut dirs = HashMap::new();
    for id in ["cast-1", "cast-2"] {
        let dir = tmp.path().join(id);
        write_stream(&dir, id);
        dirs.insert(id.to_owned(), dir);
    }
    std::fs::write(tmp.path().join("secret.m3u8"), "#EXTM3U\n#secret\n").unwrap();
    let config = MultiviewConfig::load_from_toml(doc).unwrap();
    config.validate().unwrap();
    let seeded = multiview_control::seed_resources(&config).unwrap();
    let engine = Arc::new(EnginePublisher::<EngineStateSnapshot, Event>::new(256));
    let (sender, _receiver) = command_bus(64);
    let cast = Arc::new(FakeCast {
        dirs,
        state: Mutex::new(HashMap::new()),
        activations: Mutex::new(Vec::new()),
        deactivations: Mutex::new(Vec::new()),
        error: Mutex::new(None),
        clock: Mutex::new(None),
        segments: Mutex::new(HashMap::new()),
        hidden: std::sync::atomic::AtomicBool::new(false),
        disabled: std::sync::atomic::AtomicBool::new(false),
        labels: ["cast-1", "cast-2"]
            .iter()
            .map(|id| {
                use multiview_control::cast_streams::identity::{
                    identity, Component, OutputLabels,
                };
                let labels = Arc::new(OutputLabels::new());
                labels.record(&Component::Video, 0, identity(&Component::Video, "program"));
                labels.record(&Component::Audio, 0, identity(&Component::Audio, "program"));
                labels.set_labelled_through(1);
                ((*id).to_owned(), labels)
            })
            .collect(),
    });
    let routing = FakeRouting::new();
    let now = Arc::new(AtomicU64::new(1_000_000));
    let clock_now = Arc::clone(&now);
    let streams = Arc::new(CastStreams::with_clock(Arc::new(move || {
        clock_now.load(Ordering::SeqCst)
    })));
    // Real time: the fakes refuse at once, so do not wait 10 s for a feed.
    streams.set_feed_wait(Duration::from_secs(1));
    let mut state = AppState::new(
        Arc::clone(&engine),
        sender,
        Arc::new(InMemoryRepository::new()),
        Arc::new(keys()),
    )
    .with_seeded_resources(seeded);
    if mode != Mode::Bare {
        state = state.with_base_document(serde_json::to_value(&config).unwrap());
    }
    if mode == Mode::Modeled {
        state = state.with_boot_model(Arc::new(BootModel::new(
            tmp.path().join("multiview.toml"),
            config.clone(),
            config,
            StartMode::Boot,
            false,
            None,
        )));
    }
    let state = state
        .with_output_routing({
            let seam: Arc<dyn OutputRouting> = routing.clone();
            seam
        })
        .with_cast_engine(cast.clone())
        .with_cast_streams(streams)
        .with_cast_app_id(Some("1A2B3C4D".to_owned()));
    let state = adjust(state);
    Rig {
        router: multiview_control::router(state.clone()),
        cast,
        routing,
        now,
        state,
        dir: tmp,
    }
}

fn post(path: &str, token: &str, body: &serde_json::Value) -> Request<Body> {
    support::post_json(path, token, body)
}

fn delete(path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

fn public(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder().method(method).uri(path)
}

async fn create(
    rig: &Rig,
    token: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let response = send(&rig.router, post("/api/v1/cast/streams", token, &body)).await;
    let status = response.status();
    let bytes = body_bytes(response).await;
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn token_of(doc: &serde_json::Value) -> String {
    let path = doc["path"].as_str().unwrap();
    path.strip_prefix("/cast/")
        .unwrap()
        .strip_suffix("/master.m3u8")
        .unwrap()
        .to_owned()
}

async fn fetch(rig: &Rig, path: &str) -> (StatusCode, Vec<u8>) {
    let response = send(
        &rig.router,
        public("GET", path).body(Body::empty()).unwrap(),
    )
    .await;
    let status = response.status();
    (status, body_bytes(response).await)
}

#[tokio::test]
async fn create_answers_a_43_char_token_path_and_serves_the_output() {
    let rig = rig();
    let (status, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    assert_eq!(token.len(), 43);
    assert!(token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    assert_eq!(doc["output"], "output-0");
    assert_eq!(doc["feed"], serde_json::json!({"bus": "program"}));
    assert_eq!(doc["content_type"], "application/vnd.apple.mpegurl");
    assert_eq!(doc["hls_segment_format"], "fmp4");
    assert_eq!(doc["hls_video_segment_format"], "fmp4");
    assert_eq!(doc["ready"], true);
    assert_eq!(doc["segments"], 9);
    // Program already on air: no take, pre-rolled activation.
    assert_eq!(rig.routing.takes(), Vec::new());
    assert_eq!(
        *rig.cast.activations.lock().unwrap(),
        vec![("cast-1".to_owned(), true)]
    );
    let (status, body) = fetch(&rig, &format!("/cast/{token}/master.m3u8")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(body).unwrap().contains("#cast-1"));
    // The registry holds no plaintext.
    let dump = format!("{:?}", rig.state.cast_streams);
    assert!(!dump.contains(&token));
}

#[tokio::test]
async fn pending_and_idle_expiry_and_immediate_revoke() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    rig.advance(Duration::from_secs(91));
    let (status, pending_body) = fetch(&rig, &format!("/cast/{token}/master.m3u8")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "pending expired after 90 s");

    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    for _ in 0..3 {
        rig.advance(Duration::from_secs(55));
        assert_eq!(
            fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
            StatusCode::OK
        );
    }
    rig.advance(Duration::from_secs(61));
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::NOT_FOUND,
        "idle expiry"
    );

    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    let id = doc["id"].as_str().unwrap();
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    let response = send(
        &rig.router,
        delete(&format!("/api/v1/cast/streams/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let (status, revoked_body) = fetch(&rig, &format!("/cast/{token}/master.m3u8")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "revoked at once");
    let report = send(
        &rig.router,
        public("POST", &format!("/cast/{token}/report"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(
        report.status(),
        StatusCode::NOT_FOUND,
        "report 404 on revoke"
    );
    // Identical bodies: unknown, expired, revoked, bad file.
    let (_, unknown_body) = fetch(&rig, &format!("/cast/{}/master.m3u8", "A".repeat(43))).await;
    let (_, live) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (_, bad_file) = fetch(&rig, &format!("/cast/{}/x.ts", token_of(&live))).await;
    assert_eq!(pending_body, revoked_body);
    assert_eq!(pending_body, unknown_body);
    assert_eq!(pending_body, bad_file);
}

#[tokio::test]
async fn bola_scoped_principals_and_owners() {
    let rig = rig();
    // A key confined to output-1 cannot use output-0 ...
    let (status, _) = create(&rig, SCOPED_B, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // ... nor Program (no Program scope), nor a source it may not read.
    let (status, _) = create(&rig, SCOPED_B, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = create(
        &rig,
        SCOPED,
        serde_json::json!({"feed": {"source": "secret-cam"}}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Viewer cannot create.
    let (status, _) = create(&rig, VIEWER_TOKEN, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // An output that shows a feed the caller cannot read: no token.
    let (status, _) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"output": "output-1", "feed": {"source": "secret-cam"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(rig.routing.bus("cast-2"), "src:secret-cam");
    let (status, _) = create(&rig, SCOPED_B, serde_json::json!({"output": "output-1"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "output-1 shows secret-cam");

    let (status, mine) = create(&rig, SCOPED, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{mine}");
    let id = mine["id"].as_str().unwrap();
    // Another principal: 404 on GET and DELETE, absent from its list.
    let other = send(
        &rig.router,
        support::get(&format!("/api/v1/cast/streams/{id}"), OPERATOR_2),
    )
    .await;
    assert_eq!(other.status(), StatusCode::NOT_FOUND);
    let other = send(
        &rig.router,
        delete(&format!("/api/v1/cast/streams/{id}"), OPERATOR_2),
    )
    .await;
    assert_eq!(other.status(), StatusCode::NOT_FOUND);
    let list = body_json(
        send(
            &rig.router,
            support::get("/api/v1/cast/streams", OPERATOR_2),
        )
        .await,
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 0);
    // The owner sees its path; an Admin sees the stream without the path.
    let own = body_json(
        send(
            &rig.router,
            support::get(&format!("/api/v1/cast/streams/{id}"), SCOPED),
        )
        .await,
    )
    .await;
    assert_eq!(own["path"], mine["path"]);
    let admin = send(
        &rig.router,
        support::get(&format!("/api/v1/cast/streams/{id}"), ADMIN_TOKEN),
    )
    .await;
    assert_eq!(admin.status(), StatusCode::OK);
    assert!(body_json(admin).await.get("path").is_none());
    // Lists never carry a path or a token.
    let list = body_bytes(
        send(
            &rig.router,
            support::get("/api/v1/cast/streams", ADMIN_TOKEN),
        )
        .await,
    )
    .await;
    let text = String::from_utf8(list).unwrap();
    assert!(!text.contains("\"path\"") && !text.contains(&token_of(&mine)));
    // Config lists only the outputs the caller may use.
    let config =
        body_json(send(&rig.router, support::get("/api/v1/cast/config", SCOPED)).await).await;
    assert_eq!(config["outputs"].as_array().unwrap().len(), 1);
    assert_eq!(config["receiver_app_id"], "1A2B3C4D");
    assert_eq!(config["receiver_path"], "/cast/receiver/");
    // No token in the audit log.
    let audit = rig.state.audit.list(None).unwrap();
    let audit = serde_json::to_string(&audit).unwrap();
    assert!(!audit.contains(&token_of(&mine)));
}

#[tokio::test]
async fn lifecycle_share_take_linger_and_take_back() {
    let rig = rig();
    let feed = serde_json::json!({"feed": {"source": "a"}});
    let (status, first) = create(&rig, OPERATOR_TOKEN, feed.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    // The first free output is taken (cast: op id), then activated without
    // pre-roll (the buffered packets are the old picture).
    let takes = rig.routing.takes();
    assert_eq!(takes.len(), 1);
    assert!(takes[0].operation_id.starts_with("cast:"));
    assert_eq!(takes[0].output, "cast-1");
    assert_eq!(
        *rig.cast.activations.lock().unwrap(),
        vec![("cast-1".to_owned(), false)]
    );
    // A second stream of the same feed shares the output: no take.
    let (_, second) = create(&rig, OPERATOR_2, feed.clone()).await;
    assert_eq!(second["output"], first["output"]);
    assert_eq!(rig.routing.takes().len(), 1);
    // A different feed goes to the free output.
    let (_, program) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    assert_eq!(program["output"], "output-1");
    // Every output busy with another feed: cast-capacity.
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"bus": "clean"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(doc["type"], "/problems/cast-capacity");
    // End both streams on cast-1: linger, then deactivate + take back.
    for doc in [&first, &second] {
        let token = if doc == &first {
            OPERATOR_TOKEN
        } else {
            OPERATOR_2
        };
        let id = doc["id"].as_str().unwrap();
        let r = send(
            &rig.router,
            delete(&format!("/api/v1/cast/streams/{id}"), token),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
    assert!(rig.cast.deactivations.lock().unwrap().is_empty(), "lingers");
    rig.advance(Duration::from_secs(10));
    let _ = send(
        &rig.router,
        support::get("/api/v1/cast/streams", OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(
        *rig.cast.deactivations.lock().unwrap(),
        vec!["cast-1".to_owned()]
    );
    let takes = rig.routing.takes();
    let back = takes.last().unwrap();
    assert!(back.operation_id.starts_with("cast:"));
    assert_eq!(back.video, Some(RoutedFeed::Program));
    assert_eq!(rig.routing.bus("cast-1"), "program");
    // A cast take is never persisted (no routing row written).
    let desired = multiview_control::boot_model::current_desired_config(&rig.state).unwrap();
    assert!(
        desired
            .get("routing")
            .is_none_or(|r| r.get("output").is_none()),
        "{desired}"
    );
}

/// The cast API's own take back to Program, made when the last stream's
/// linger ends (the slot is already gone), is a requested change: its
/// identities are registered with the engine's labeller, so the engine
/// labels the move back as requested, not engine-minted. Before, it was
/// labelled engine-minted and every later cast on the output was refused
/// MoQ/WebRTC clearance ("no clearance for the output now") and fell to
/// HLS until some other take was registered (mda001, Dec 2026).
#[tokio::test]
async fn the_take_back_after_the_linger_is_registered_as_requested() {
    use multiview_control::cast_streams::identity::{
        engine_minted, identity, video_content, Component, Consumed,
    };
    let rig = rig();
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let id = doc["id"].as_str().unwrap();
    let r = send(
        &rig.router,
        delete(&format!("/api/v1/cast/streams/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    rig.advance(Duration::from_secs(10));
    let _ = send(
        &rig.router,
        support::get("/api/v1/cast/streams", OPERATOR_TOKEN),
    )
    .await;
    let back = rig.routing.takes().last().cloned().unwrap();
    assert_eq!(back.video, Some(RoutedFeed::Program), "taken back");
    // What the engine's labeller does with the move back to Program.
    let labels = rig.cast.labels["cast-1"].clone();
    let program = identity(&Component::Video, &video_content("program", None));
    let mut consumed = Consumed::default();
    assert_eq!(
        labels.label(program, &mut consumed),
        program,
        "requested: labelled with its own identity, not {:#x}",
        engine_minted(program)
    );
}

#[tokio::test]
async fn refusals_pass_through_and_release_the_stream() {
    let rig = rig();
    *rig.routing.refuse.lock().unwrap() = Some("refused:feed-not-fresh".to_owned());
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(doc["type"], "/problems/refused-feed-not-fresh");
    let list = body_json(
        send(
            &rig.router,
            support::get("/api/v1/cast/streams", OPERATOR_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 0);
    *rig.routing.refuse.lock().unwrap() = None;
    *rig.routing.no_encoder.lock().unwrap() = true;
    rig.advance(Duration::from_secs(4));
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(doc["type"], "/problems/cast-no-encoder");
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"source": "nope"}}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{doc}");
    rig.advance(Duration::from_secs(4));
    // Engine not usable: cast-unavailable with its text.
    *rig.cast.error.lock().unwrap() = Some("the cast directory is not writable".to_owned());
    let (status, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(doc["type"], "/problems/cast-unavailable");
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"output": "output-0"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(doc["detail"], "the cast directory is not writable");
}

/// [`FakeRouting::slow_feed`] for a feed that never gets a picture.
fn slow_feed(rig: &Rig, hold: Duration) {
    rig.routing.slow_feed(hold, None);
}

/// Far longer than a stalled test runner delays a refusal: the wait for the
/// feed is not over before what the test is about has happened.
const ROOM: Duration = Duration::from_secs(10);

/// Let the linger of an output without streams pass: the first sweep sees it
/// empty, the second ends it.
fn end_linger(rig: &Rig) {
    multiview_control::cast_streams::lifecycle::sweep_now(&rig.state);
    rig.advance(Duration::from_secs(11));
    multiview_control::cast_streams::lifecycle::sweep_now(&rig.state);
}

/// The takes back to Program submitted so far.
fn taken_back(rig: &Rig) -> usize {
    let takes = rig.routing.takes();
    takes
        .iter()
        .filter(|t| t.video == Some(RoutedFeed::Program))
        .count()
}

/// [`FakeRouting::show`].
fn show(rig: &Rig, bus: &str, pending: Option<&str>) {
    rig.routing.show(bus, pending);
}

/// Run `hook` inside each cast take to a feed ([`FakeRouting::on_cast_take`]).
fn on_cast_take(rig: &Rig, hook: impl Fn(&FakeRouting, usize) + Send + Sync + 'static) {
    *rig.routing.on_cast_take.lock().unwrap() = Some(Box::new(hook));
}

/// Someone else takes cast-1 to `secret-cam` on the routing page.
async fn foreign_take(rig: &Rig) {
    *rig.routing.slow.lock().unwrap() = None;
    *rig.routing.refuse.lock().unwrap() = None;
    let feed = serde_json::json!({"source": "secret-cam"});
    let r = send(
        &rig.router,
        route_take(ADMIN_TOKEN, "foreign", "output-0", feed),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(rig.routing.bus("cast-1"), "src:secret-cam");
}

fn source_a() -> serde_json::Value {
    serde_json::json!({"feed": {"source": "a"}})
}

/// The claim is gone, and a take of ours that lands late is taken back to
/// Program after the linger.
fn assert_nothing_left(rig: &Rig) {
    assert!(rig.state.cast_streams.list().is_empty(), "a claim is left");
    show(rig, "src:a", None);
    end_linger(rig);
    assert!(rig.state.cast_streams.slots().is_empty(), "a slot is left");
    let last = rig.routing.takes().last().cloned().unwrap();
    assert_eq!(last.video, Some(RoutedFeed::Program), "taken back");
}

/// Review of #745: someone else's take while a start waits for its feed
/// stays on the output after the linger.
#[tokio::test]
async fn a_foreign_take_during_the_wait_is_never_taken_back() {
    let rig = rig();
    rig.state.cast_streams.set_feed_wait(ROOM);
    // Theirs has 1 s to land before our first take is refused.
    slow_feed(&rig, Duration::from_secs(1));
    let other = async {
        while rig.routing.takes().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        foreign_take(&rig).await;
    };
    let ((status, doc), ()) = tokio::join!(create(&rig, OPERATOR_TOKEN, source_a()), other);
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/superseded");
    end_linger(&rig);
    assert!(rig.state.cast_streams.slots().is_empty(), "a slot is left");
    assert_eq!(taken_back(&rig), 0);
    assert_eq!(rig.routing.bus("cast-1"), "src:secret-cam");
}

/// #1124: someone else's take that lands when the wait has already run out is
/// the reason to give, not the missing picture. Our own refused take that the
/// readback still shows as pending is not someone else's.
#[tokio::test]
async fn a_foreign_take_at_the_end_of_the_wait_is_superseded() {
    for (bus, pending, reason) in [
        ("src:secret-cam", None, "superseded"),
        ("program", Some("src:secret-cam"), "superseded"),
        ("program", Some("src:a"), "refused-feed-not-fresh"),
    ] {
        let rig = rig();
        // No wait at all: it has run out whenever the refusal arrives.
        rig.state.cast_streams.set_feed_wait(Duration::ZERO);
        *rig.routing.refuse.lock().unwrap() = Some("refused:feed-not-fresh".to_owned());
        on_cast_take(&rig, move |routing, _| routing.show(bus, pending));
        let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{doc}");
        assert_eq!(doc["type"], format!("/problems/{reason}"), "{pending:?}");
        assert_eq!(rig.routing.takes().len(), 1, "{pending:?}");
        if reason == "superseded" {
            end_linger(&rig);
            assert_eq!(taken_back(&rig), 0, "{pending:?}");
            assert_eq!(rig.routing.bus("cast-1"), bus);
        }
    }
}

/// The same when the time runs out on a later take that never answers.
#[tokio::test]
async fn a_foreign_take_during_a_take_without_an_answer_is_superseded() {
    let rig = rig();
    rig.state.cast_streams.set_feed_wait(Duration::from_secs(5));
    *rig.routing.refuse.lock().unwrap() = Some("refused:feed-not-fresh".to_owned());
    on_cast_take(&rig, |routing, count| {
        if count == 2 {
            routing.show("src:secret-cam", None);
            routing.slow_feed(Duration::from_secs(60), None);
        }
    });
    let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/superseded");
    assert_eq!(rig.routing.takes().len(), 2);
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 0);
    assert_eq!(rig.routing.bus("cast-1"), "src:secret-cam");
}

/// The same for a take during the linger after a refused start.
#[tokio::test]
async fn a_foreign_take_after_a_refusal_is_never_taken_back() {
    let rig = rig();
    slow_feed(&rig, Duration::from_millis(100));
    let (status, _) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    foreign_take(&rig).await;
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 0);
    assert_eq!(rig.routing.bus("cast-1"), "src:secret-cam");
}

/// The same for a take during the linger after a cast that played.
#[tokio::test]
async fn a_foreign_take_after_a_cast_ended_is_never_taken_back() {
    let rig = rig();
    let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let path = format!("/api/v1/cast/streams/{}", doc["id"].as_str().unwrap());
    let r = send(&rig.router, delete(&path, OPERATOR_TOKEN)).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    foreign_take(&rig).await;
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 0);
    assert_eq!(rig.routing.bus("cast-1"), "src:secret-cam");
}

/// The same when that take is to the very feed the cast had put there, also
/// when only the take's record names the feed.
#[tokio::test]
async fn a_foreign_take_of_the_same_feed_is_never_taken_back() {
    for feedless in [false, true] {
        same_feed_take(feedless).await;
    }
}

async fn same_feed_take(feedless: bool) {
    let rig = rig();
    let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let path = format!("/api/v1/cast/streams/{}", doc["id"].as_str().unwrap());
    let _ = send(&rig.router, delete(&path, OPERATOR_TOKEN)).await;
    rig.routing.feedless.store(feedless, Ordering::SeqCst);
    take_settled(&rig, "same", serde_json::json!({"source": "a"})).await;
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 0, "feedless: {feedless}");
    assert_eq!(rig.routing.bus("cast-1"), "src:a");
}

/// Someone else takes the output to the feed a start waits for: the start
/// uses it as it is, and the picture stays theirs when the cast ends.
#[tokio::test]
async fn a_foreign_take_of_the_awaited_feed_is_shared_not_owned() {
    let rig = rig();
    rig.state.cast_streams.set_feed_wait(ROOM);
    slow_feed(&rig, Duration::from_millis(100));
    let mut events = rig.state.engine.subscribe();
    let other = async {
        // Our first take is refused: theirs lands before our next one.
        let refused = async {
            loop {
                if let Event::RouteOutput(o) = events.recv().await.unwrap().event.as_ref() {
                    if o.outcome == "refused:feed-not-fresh" {
                        return;
                    }
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), refused)
            .await
            .expect("the first take is refused");
        *rig.routing.slow.lock().unwrap() = None;
        // On the output at once, before the start runs again (`biased` polls
        // this first); their take through the API then settles.
        show(&rig, "src:a", None);
        take_settled(&rig, "awaited", serde_json::json!({"source": "a"})).await;
    };
    let start = create(&rig, OPERATOR_TOKEN, source_a());
    let ((), (status, doc)) = tokio::join!(biased; other, start);
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let takes = rig.routing.takes();
    let ours = takes.iter().filter(|t| t.operation_id.starts_with("cast:"));
    assert_eq!(ours.count(), 1, "no second take of ours");
    let path = format!("/api/v1/cast/streams/{}", doc["id"].as_str().unwrap());
    let r = send(&rig.router, delete(&path, OPERATOR_TOKEN)).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 0);
    assert_eq!(rig.routing.bus("cast-1"), "src:a");
}

/// A foreign take still in progress when the linger ends wins too; when the
/// engine refuses it, our feed is still taken back later.
#[tokio::test]
async fn a_pending_foreign_take_defers_the_take_back() {
    let rig = rig();
    let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let path = format!("/api/v1/cast/streams/{}", doc["id"].as_str().unwrap());
    let _ = send(&rig.router, delete(&path, OPERATOR_TOKEN)).await;
    show(&rig, "src:a", Some("src:secret-cam"));
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 0, "the pending take wins");
    show(&rig, "src:a", None);
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 1, "it was refused: ours goes back");
    assert!(rig.state.cast_streams.slots().is_empty(), "a slot is left");
}

/// A foreign take that never settles is waited for a bounded time, then the
/// output is left to it.
#[tokio::test]
async fn a_foreign_take_that_never_settles_ends_the_linger() {
    let rig = rig();
    let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let path = format!("/api/v1/cast/streams/{}", doc["id"].as_str().unwrap());
    let _ = send(&rig.router, delete(&path, OPERATOR_TOKEN)).await;
    show(&rig, "src:a", Some("src:secret-cam"));
    for _ in 0..10 {
        end_linger(&rig);
    }
    assert!(rig.state.cast_streams.slots().is_empty(), "still lingering");
    assert_eq!(taken_back(&rig), 0);
    assert_eq!(*rig.cast.deactivations.lock().unwrap(), vec!["cast-1"]);
}

/// A new cast on an output whose take-back was deferred is not given the old
/// cast's feeds: when it ends, that feed can be someone else's.
#[tokio::test]
async fn a_new_cast_does_not_inherit_the_old_feeds() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    let path = format!("/api/v1/cast/streams/{}", doc["id"].as_str().unwrap());
    let _ = send(&rig.router, delete(&path, OPERATOR_TOKEN)).await;
    show(&rig, "src:a", Some("src:foreign"));
    end_linger(&rig);
    assert_eq!(rig.state.cast_streams.slots().len(), 1, "deferred");
    show(&rig, "src:a", None);
    let next = serde_json::json!({"feed": {"source": "secret-cam"}, "output": "output-0"});
    let (status, doc) = create(&rig, OPERATOR_TOKEN, next).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let path = format!("/api/v1/cast/streams/{}", doc["id"].as_str().unwrap());
    let _ = send(&rig.router, delete(&path, OPERATOR_TOKEN)).await;
    show(&rig, "src:a", None);
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 0, "src:a is not this cast's feed");
}

/// The caller's grants are checked again before each re-issued take: a source,
/// the output or the whole key taken away during the wait stops the start.
#[tokio::test]
async fn a_grant_lost_during_the_wait_stops_the_takes() {
    for lost in ["a", "output-0", "key"] {
        let rig = rig();
        rig.state.cast_streams.set_feed_wait(ROOM);
        slow_feed(&rig, Duration::from_millis(100));
        let keys = Arc::clone(&rig.state.api_keys);
        on_cast_take(&rig, move |_, count| {
            if count > 1 {
                return;
            }
            if lost == "key" {
                assert!(keys.revoke("cs-scoped"));
            } else {
                let mut principal = keys.principal_for_key("cs-scoped").unwrap();
                let left = principal.scoped_object_ids.take().unwrap();
                principal.scoped_object_ids =
                    Some(left.into_iter().filter(|id| id != lost).collect());
                assert!(keys.set_principal("cs-scoped", principal));
            }
        });
        let (status, doc) = create(&rig, SCOPED, source_a()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{lost}: {doc}");
        assert_eq!(doc["type"], "/problems/forbidden");
        assert_eq!(rig.routing.takes().len(), 1, "{lost}: no further take");
        assert_nothing_left(&rig);
    }
}

/// Our own take is taken back while it is still in progress, and also when
/// the engine publishes no readback.
#[tokio::test]
async fn our_own_take_is_taken_back_while_pending_or_unseen() {
    for unseen in [false, true] {
        let rig = rig();
        *rig.routing.refuse.lock().unwrap() = Some("refused:capacity".to_owned());
        let (status, _) = create(&rig, OPERATOR_TOKEN, source_a()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        *rig.routing.refuse.lock().unwrap() = None;
        if unseen {
            rig.routing.blind.store(true, Ordering::SeqCst);
        } else {
            show(&rig, "program", Some("src:a"));
        }
        end_linger(&rig);
        assert_eq!(taken_back(&rig), 1, "unseen: {unseen}");
    }
}

/// A refused start on an output that still shows an earlier cast's feed: that
/// feed is ours as well and is taken back.
#[tokio::test]
async fn a_refused_start_still_takes_the_earlier_cast_back() {
    let rig = rig();
    let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let path = format!("/api/v1/cast/streams/{}", doc["id"].as_str().unwrap());
    let _ = send(&rig.router, delete(&path, OPERATOR_TOKEN)).await;
    *rig.routing.refuse.lock().unwrap() = Some("refused:capacity".to_owned());
    let next = serde_json::json!({"feed": {"source": "secret-cam"}, "output": "output-0"});
    let (status, doc) = create(&rig, OPERATOR_TOKEN, next).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    *rig.routing.refuse.lock().unwrap() = None;
    assert_eq!(rig.routing.bus("cast-1"), "src:a");
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 1);
}

/// ABUSE-1 is not weaker: the feed of a stream the server revoked (its
/// owner's key is gone) still leaves the output.
#[tokio::test]
async fn the_feed_of_a_revoked_stream_is_taken_back() {
    let rig = rig();
    let (status, doc) = create(&rig, SCOPED, source_a()).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let id = doc["id"].as_str().unwrap();
    assert!(rig.state.cast_streams.revoke(id, "revoked: test").is_some());
    end_linger(&rig);
    assert_eq!(taken_back(&rig), 1);
    assert_eq!(rig.routing.bus("cast-1"), "program");
}

/// #745: a feed whose first routed picture arrives only after the engine's
/// prime deadline starts, instead of failing on the first refused take.
#[tokio::test]
async fn a_feed_fresh_only_after_the_prime_deadline_starts() {
    let rig = rig();
    rig.state.cast_streams.set_feed_wait(ROOM);
    slow_feed(&rig, Duration::from_millis(100));
    // The first take is refused; the picture comes while the second is held.
    on_cast_take(&rig, |routing, count| {
        if count == 2 {
            routing.slow_feed(Duration::from_secs(60), Some(Duration::from_millis(50)));
        }
    });
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let takes = rig.routing.takes();
    assert!(takes.len() >= 2, "re-issued: {}", takes.len());
    assert!(takes.iter().all(|t| t.output == "cast-1"));
    let ops: std::collections::HashSet<_> = takes.iter().map(|t| &t.operation_id).collect();
    assert_eq!(ops.len(), takes.len(), "every take has its own operation");
    assert_eq!(rig.state.cast_streams.list().len(), 1);
}

/// #745: a dead source still fails, within the production limit and at the
/// production prime deadline, and says that it has no picture.
#[tokio::test]
async fn a_feed_that_never_becomes_fresh_fails_within_the_limit() {
    use multiview_control::cast_streams::lifecycle::FEED_WAIT;
    let rig = rig();
    rig.state.cast_streams.set_feed_wait(FEED_WAIT);
    slow_feed(&rig, Duration::from_millis(1_700));
    let started = std::time::Instant::now();
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"source": "a"}}),
    )
    .await;
    let took = started.elapsed();
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/refused-feed-not-fresh");
    let detail = doc["detail"].as_str().unwrap();
    assert!(detail.contains("The source has no picture"), "{detail}");
    assert!(took >= FEED_WAIT, "waited only {took:?}");
    assert!(took < Duration::from_secs(13), "waited {took:?}");
    assert_nothing_left(&rig);
}

/// A slow cadence (50 ticks take long): the last take is cut at the limit,
/// and the answer still names the missing picture, not a busy engine.
#[tokio::test]
async fn the_limit_during_a_later_take_still_says_no_picture() {
    let rig = rig();
    // One take is refused at 0.1 s, long before the 2 s wait ends also on a
    // loaded machine; the engine still works on the next one at the 4 s limit.
    rig.state.cast_streams.set_feed_wait(Duration::from_secs(2));
    slow_feed(&rig, Duration::from_millis(100));
    on_cast_take(&rig, |routing, count| {
        if count == 2 {
            routing.show("program", Some("src:a"));
            routing.slow_feed(Duration::from_secs(60), None);
        }
    });
    let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/refused-feed-not-fresh");
    assert_eq!(rig.routing.takes().len(), 2);
    assert_nothing_left(&rig);
}

/// An engine that refuses at once is asked again at a bounded rate.
#[tokio::test]
async fn an_immediate_refusal_does_not_spin() {
    let rig = rig();
    *rig.routing.refuse.lock().unwrap() = Some("refused:feed-not-fresh".to_owned());
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    // 1 s of waiting at one take per 500 ms, and the first take.
    let takes = rig.routing.takes().len();
    assert!((2..=3).contains(&takes), "{takes} takes");
}

/// Only a missing picture is waited for: every other outcome (here an
/// operator take that replaced ours) answers at once.
#[tokio::test]
async fn other_refusals_are_not_retried() {
    for outcome in ["superseded", "refused:capacity"] {
        let rig = rig();
        *rig.routing.refuse.lock().unwrap() = Some(outcome.to_owned());
        let (status, _) = create(
            &rig,
            OPERATOR_TOKEN,
            serde_json::json!({"feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(rig.routing.takes().len(), 1, "{outcome}");
    }
}

/// #745: a take someone else makes on the output between two of ours wins:
/// the start gives up instead of taking the output back.
#[tokio::test]
async fn a_retry_never_overrides_another_take() {
    let rig = rig();
    rig.state.cast_streams.set_feed_wait(ROOM);
    slow_feed(&rig, Duration::from_millis(100));
    on_cast_take(&rig, |routing, _| {
        routing.show("program", Some("src:secret-cam"));
    });
    let (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/superseded");
    assert_eq!(rig.routing.takes().len(), 1);
}

/// #745: a request dropped while it waits for its feed leaves no claim.
#[tokio::test]
async fn a_cancelled_start_leaves_no_claim() {
    let rig = rig();
    slow_feed(&rig, Duration::from_secs(60));
    // Dropped once its take is sent, however long it takes to get there.
    let taken = async {
        while rig.routing.takes().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        biased;
        (status, doc) = create(&rig, OPERATOR_TOKEN, source_a()) => {
            panic!("not waiting any more when it was dropped: {status} {doc}");
        }
        () = taken => {}
    }
    assert_eq!(rig.routing.takes().len(), 1);
    assert_nothing_left(&rig);
}

/// The same over a real connection: the client goes away mid-request.
#[tokio::test]
async fn a_disconnected_client_leaves_no_claim() {
    use tokio::io::AsyncWriteExt;
    let rig = rig();
    slow_feed(&rig, Duration::from_secs(60));
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (_stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(multiview_control::serve_with(
        listener,
        rig.state.clone(),
        multiview_control::ServeOptions::default(),
        async move {
            let _ = stopped.await;
        },
    ));
    let body = r#"{"feed":{"source":"a"}}"#;
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    client
        .write_all(
            format!(
                "POST /api/v1/cast/streams HTTP/1.1\r\nHost: {addr}\r\n\
                 Authorization: Bearer {OPERATOR_TOKEN}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let until = |claims: usize| {
        let state = rig.state.clone();
        async move {
            // Well below the 3 s after which the take wait itself gives up.
            for _ in 0..100 {
                if state.cast_streams.list().len() == claims {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            false
        }
    };
    assert!(until(1).await, "the start never claimed");
    drop(client);
    assert!(until(0).await, "the claim outlived its client");
    assert_nothing_left(&rig);
    server.abort();
}

/// #745: one log line per refused start names the output, the feed and the
/// outcome; a name the server does not know is never echoed.
#[test]
fn a_refused_start_is_logged_once() {
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    // With one subscriber alive, a log line that another test's thread reaches
    // first is cached as "nobody listens" for the whole process. With two,
    // `tracing` asks them all, whichever thread comes first.
    let _second = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .finish(),
    );
    let _guard = tracing::subscriber::set_default(subscriber);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let rig = rig();
        slow_feed(&rig, Duration::from_millis(100));
        for source in ["a", "https://example.test/x.m3u8?key=canary-745"] {
            let (status, _) = create(
                &rig,
                OPERATOR_TOKEN,
                serde_json::json!({"feed": {"source": source}}),
            )
            .await;
            assert!(status.is_client_error());
        }
        let logs = capture.0.lock().unwrap().clone();
        let lines: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains("cast: start refused"))
            .collect();
        assert_eq!(lines.len(), 2, "{logs}");
        for part in ["output-0", "src:a", "refused-feed-not-fresh"] {
            assert!(lines[0].contains(part), "{part}: {}", lines[0]);
        }
        assert!(lines[1].contains("unknown-feed"), "{}", lines[1]);
        assert!(!logs.contains("canary-745"), "{logs}");
    });
}

/// ADR-0113 K2a: a cast of Clean while a downstream keyer is defined is
/// refused exactly as a take is (409 `clean-unavailable-with-dsk`), and no
/// stream or take is left behind.
#[tokio::test]
async fn a_cast_of_clean_with_a_dsk_defined_is_refused() {
    let rig = rig();
    *rig.routing.plan_refusal.lock().unwrap() = Some(PlanRefusal::CleanUnavailableWithDsk);
    let (status, doc) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"bus": "clean"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/clean-unavailable-with-dsk");
    assert!(rig.routing.takes().is_empty(), "no take was submitted");
    let list = body_json(
        send(
            &rig.router,
            support::get("/api/v1/cast/streams", OPERATOR_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 0, "no stream was created");
}

#[tokio::test]
async fn no_engine_is_cast_unavailable() {
    let rig = rig();
    let mut state = rig.state.clone();
    state.cast_engine = None;
    let router = multiview_control::router(state);
    let response = send(
        &router,
        post(
            "/api/v1/cast/streams",
            OPERATOR_TOKEN,
            &serde_json::json!({}),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_json(response).await["type"],
        "/problems/cast-unavailable"
    );
}

#[tokio::test]
async fn caps_and_creation_rate() {
    let rig = rig();
    for i in 0..8 {
        if i % 4 == 0 && i > 0 {
            rig.advance(Duration::from_secs(4));
        }
        let (status, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
        assert_eq!(status, StatusCode::CREATED, "{i}: {doc}");
    }
    rig.advance(Duration::from_secs(4));
    let (status, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "9th per principal");
    assert_eq!(doc["type"], "/problems/cast-capacity");
    // Rate: a burst of 4, then 429.
    for _ in 0..4 {
        let _ = create(&rig, ADMIN_TOKEN, serde_json::json!({})).await;
    }
    let response = send(
        &rig.router,
        post("/api/v1/cast/streams", ADMIN_TOKEN, &serde_json::json!({})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn the_33rd_stream_is_cast_capacity() {
    let rig = rig();
    let owners = [OPERATOR_TOKEN, OPERATOR_2, ADMIN_TOKEN, SCOPED];
    for round in 0..2 {
        for owner in owners {
            for _ in 0..4 {
                let (status, doc) = create(&rig, owner, serde_json::json!({})).await;
                assert_eq!(status, StatusCode::CREATED, "{round} {doc}");
            }
        }
        rig.advance(Duration::from_secs(5));
    }
    let list = body_json(
        send(
            &rig.router,
            support::get("/api/v1/cast/streams", ADMIN_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(list.as_array().unwrap().len(), 32);
    let (status, doc) = create(&rig, FRESH, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/cast-capacity");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one walk through the whole media contract
async fn media_types_cache_cors_range_head_and_scope() {
    let rig = rig();
    let (_, a) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (_, b) = create(
        &rig,
        OPERATOR_TOKEN,
        serde_json::json!({"feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(b["output"], "output-1");
    let ta = token_of(&a);
    let get = |path: String, origin: bool| {
        let mut r = public("GET", &path);
        if origin {
            r = r.header(header::ORIGIN, "https://cast.example");
        }
        r.body(Body::empty()).unwrap()
    };
    let r = send(&rig.router, get(format!("/cast/{ta}/master.m3u8"), true)).await;
    assert_eq!(r.status(), StatusCode::OK);
    let h = r.headers();
    assert_eq!(h[header::CONTENT_TYPE], "application/vnd.apple.mpegurl");
    // ABUSE-2: the token surface overrides the public-HLS cache tiers.
    assert_eq!(h[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        h[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://cast.example"
    );
    assert_eq!(h[header::VARY], "Origin");
    assert_eq!(
        h[header::ACCESS_CONTROL_EXPOSE_HEADERS],
        "Content-Length, Content-Range"
    );
    let r = send(&rig.router, get(format!("/cast/{ta}/seg-v-1-0.m4s"), true)).await;
    assert_eq!(r.headers()[header::CONTENT_TYPE], "video/iso.segment");
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    let r = send(
        &rig.router,
        get(format!("/cast/{ta}/init-v-1-0.mp4"), false),
    )
    .await;
    assert_eq!(r.headers()[header::CONTENT_TYPE], "video/mp4");
    // Range => 206; HEAD => length, no body.
    let r = send(
        &rig.router,
        public("GET", &format!("/cast/{ta}/seg-v-1-0.m4s"))
            .header(header::RANGE, "bytes=0-99")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(body_bytes(r).await.len(), 100);
    let r = send(
        &rig.router,
        public("HEAD", &format!("/cast/{ta}/seg-v-1-0.m4s"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_LENGTH], "1000");
    // 404 carries CORS too; OPTIONS preflight.
    let r = send(
        &rig.router,
        get(format!("/cast/{}/master.m3u8", "B".repeat(43)), true),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://cast.example"
    );
    let r = send(
        &rig.router,
        public("OPTIONS", &format!("/cast/{ta}/master.m3u8"))
            .header(header::ORIGIN, "https://cast.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        r.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
        "GET, HEAD, OPTIONS"
    );
    assert_eq!(
        r.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
        "Range, Content-Type, Accept-Encoding"
    );
    // Token A serves output A only.
    let (_, body) = fetch(&rig, &format!("/cast/{ta}/master.m3u8")).await;
    assert!(String::from_utf8(body).unwrap().contains("#cast-1"));
    // Traversal, encoded traversal, absolute paths, symlink escape: 404.
    std::os::unix::fs::symlink(
        rig.dir.path().join("secret.m3u8"),
        rig.dir.path().join("cast-1").join("escape.m3u8"),
    )
    .unwrap();
    for path in [
        format!("/cast/{ta}/../secret.m3u8"),
        format!("/cast/{ta}/%2e%2e%2fsecret.m3u8"),
        format!("/cast/{ta}/..%2Fsecret.m3u8"),
        format!("/cast/{ta}/%2Fetc%2Fpasswd.m3u8"),
        format!("/cast/{ta}/escape.m3u8"),
        format!("/cast/{ta}/cast-2/master.m3u8"),
        "/cast/x".to_owned(),
        "/cast/".to_owned(),
    ] {
        let (status, body) = fetch(&rig, &path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body, b"not found\n", "{path}");
    }
    // Fetch counters (no token) on the owner's GET.
    let id = a["id"].as_str().unwrap();
    let doc = body_json(
        send(
            &rig.router,
            support::get(&format!("/api/v1/cast/streams/{id}"), OPERATOR_TOKEN),
        )
        .await,
    )
    .await;
    assert!(doc["fetches"]["playlists"].as_u64().unwrap() >= 2);
    assert!(doc["fetches"]["segments"].as_u64().unwrap() >= 3);
}

/// #418: a `WebVTT` subtitle segment of the stream is served as `text/vtt`
/// under the same token checks and counted as a segment fetch; another
/// subtitle extension is not served.
#[tokio::test]
async fn webvtt_segments_are_served_as_text_vtt_and_counted_as_segments() {
    let rig = rig();
    let (_, a) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let ta = token_of(&a);
    let dir = rig.dir.path().join("cast-1");
    std::fs::write(dir.join("sub0-1-0.vtt"), "WEBVTT\n\n").unwrap();
    std::fs::write(dir.join("sub0-1-0.srt"), "1\n").unwrap();
    let r = send(
        &rig.router,
        public("GET", &format!("/cast/{ta}/sub0-1-0.vtt"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], "text/vtt");
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(body_bytes(r).await, b"WEBVTT\n\n");
    let (status, body) = fetch(&rig, &format!("/cast/{ta}/sub0-1-0.srt")).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::NOT_FOUND, &b"not found\n"[..])
    );
    let (status, _) = fetch(&rig, &format!("/cast/{}/sub0-1-0.vtt", "B".repeat(43))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let id = a["id"].as_str().unwrap();
    let doc = body_json(
        send(
            &rig.router,
            support::get(&format!("/api/v1/cast/streams/{id}"), OPERATOR_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(doc["fetches"]["segments"], 1, "{doc}");
    assert_eq!(doc["fetches"]["playlists"], 0, "{doc}");
}

fn report_req(token: &str, body: Vec<u8>) -> Request<Body> {
    public("POST", &format!("/cast/{token}/report"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, "https://receiver.example")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn receiver_reports_size_rate_and_owner_view() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    let report =
        serde_json::json!({"v": 1, "state": "playing", "error": null, "stats": {"width": 640}});
    let r = send(
        &rig.router,
        report_req(&token, serde_json::to_vec(&report).unwrap()),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://receiver.example"
    );
    let r = send(&rig.router, report_req(&token, b"{}".to_vec())).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "1/s per token");
    rig.advance(Duration::from_secs(1));
    let big = format!("{{\"pad\":\"{}\"}}", "x".repeat(2100));
    let r = send(&rig.router, report_req(&token, big.into_bytes())).await;
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let r = send(&rig.router, report_req(&token, b"[1,2]".to_vec())).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = send(&rig.router, report_req(&"C".repeat(43), b"{}".to_vec())).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let preflight = send(
        &rig.router,
        public("OPTIONS", &format!("/cast/{token}/report"))
            .header(header::ORIGIN, "https://receiver.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
        "POST, OPTIONS"
    );
    let id = doc["id"].as_str().unwrap();
    let doc = body_json(
        send(
            &rig.router,
            support::get(&format!("/api/v1/cast/streams/{id}"), OPERATOR_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(doc["last_report"]["report"]["state"], "playing");
}

#[tokio::test]
async fn receiver_app_routes_headers_and_precedence() {
    let rig = rig();
    for (path, ty) in [
        ("/cast/receiver/", "text/html; charset=utf-8"),
        ("/cast/receiver/index.html", "text/html; charset=utf-8"),
        (
            "/cast/receiver/receiver.js",
            "text/javascript; charset=utf-8",
        ),
        ("/cast/receiver/receiver.css", "text/css; charset=utf-8"),
        ("/cast/receiver/probe.js", "text/javascript; charset=utf-8"),
        (
            "/cast/receiver/moq-vendor.js",
            "text/javascript; charset=utf-8",
        ),
    ] {
        let r = send(
            &rig.router,
            public("GET", path)
                .header(header::USER_AGENT, "Mozilla/5.0 CrKey/1.56.500000")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            r.status(),
            StatusCode::OK,
            "{path}: precedence over /cast/{{token}}/{{file}}"
        );
        let h = r.headers();
        assert_eq!(h[header::CONTENT_TYPE], ty);
        assert_eq!(h[header::CACHE_CONTROL], "no-cache");
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(h[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(
            h[header::CONTENT_SECURITY_POLICY],
            multiview_control::routes::cast_public::RECEIVER_CSP
        );
        assert_eq!(
            h[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'; script-src 'self' https://www.gstatic.com https://ajax.googleapis.com; style-src 'self' 'unsafe-inline'; img-src 'self' data:; media-src 'self' https: blob:; connect-src 'self' https: ws://localhost:8008; font-src 'self' https://fonts.gstatic.com; worker-src blob:"
        );
    }
    let r = send(
        &rig.router,
        public("GET", "/cast/receiver").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(r.headers()[header::LOCATION], "/cast/receiver/");
    let config = body_json(
        send(
            &rig.router,
            support::get("/api/v1/cast/config", VIEWER_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(config["receiver_last_fetch"]["cast_device"], true);
    // The embedded receiver is byte-identical to its source.
    let js = body_bytes(
        send(
            &rig.router,
            public("GET", "/cast/receiver/receiver.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(js, include_bytes!("../src/cast_receiver/receiver.js"));
    let probe = body_bytes(
        send(
            &rig.router,
            public("GET", "/cast/receiver/probe.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(probe, include_bytes!("../src/cast_receiver/probe.js"));
    // The page loads the probe BEFORE the receiver (ADR-0114 slice 2).
    let html = String::from_utf8(
        body_bytes(
            send(
                &rig.router,
                public("GET", "/cast/receiver/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await,
    )
    .unwrap();
    let (p, r) = (
        html.find("<script src=\"probe.js\">").unwrap(),
        html.find("<script src=\"receiver.js\">").unwrap(),
    );
    assert!(p < r, "probe.js loads before receiver.js");
}

/// ADR-0114 slices 4 and 5: the rung scripts are served with the receiver's
/// headers, byte for byte, and `ladder.js` loads between `probe.js` and
/// `receiver.js`.
#[tokio::test]
async fn the_rung_scripts_are_served_and_ordered() {
    let rig = rig();
    let files: [(&str, &[u8]); 4] = [
        (
            "ladder.js",
            include_bytes!("../src/cast_receiver/ladder.js"),
        ),
        ("moq.js", include_bytes!("../src/cast_receiver/moq.js")),
        (
            "moq-vendor.js",
            include_bytes!("../src/cast_receiver/moq-vendor.js"),
        ),
        ("rtc.js", include_bytes!("../src/cast_receiver/rtc.js")),
    ];
    for (name, bytes) in files {
        let r = send(
            &rig.router,
            public("GET", &format!("/cast/receiver/{name}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK, "{name}");
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8",
            "{name}"
        );
        assert!(r.headers().contains_key(header::CONTENT_SECURITY_POLICY));
        assert_eq!(body_bytes(r).await, bytes, "{name}");
    }
    let html = String::from_utf8(
        body_bytes(
            send(
                &rig.router,
                public("GET", "/cast/receiver/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await,
        )
        .await,
    )
    .unwrap();
    let (p, l, r) = (
        html.find("<script src=\"probe.js\">").unwrap(),
        html.find("<script src=\"ladder.js\">").unwrap(),
        html.find("<script src=\"receiver.js\">").unwrap(),
    );
    assert!(
        p < l && l < r,
        "ladder.js loads between probe.js and receiver.js"
    );
}

/// Captures every tracing event and span field as text.
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<String>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap()
            .push_str(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn the_token_never_reaches_a_log_line_an_event_or_the_audit_log() {
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::FULL)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let rig = rig();
        let mut events = rig.state.engine.subscribe();
        let (_, doc) = create(
            &rig,
            OPERATOR_TOKEN,
            serde_json::json!({"feed": {"source": "a"}}),
        )
        .await;
        let token = token_of(&doc);
        for path in ["master.m3u8", "nope.m3u8", "seg-v-1-0.m4s"] {
            let _ = fetch(&rig, &format!("/cast/{token}/{path}")).await;
        }
        let _ = send(
            &rig.router,
            report_req(&token, b"{\"state\":\"error\"}".to_vec()),
        )
        .await;
        let id = doc["id"].as_str().unwrap();
        let _ = send(
            &rig.router,
            delete(&format!("/api/v1/cast/streams/{id}"), OPERATOR_TOKEN),
        )
        .await;
        rig.advance(Duration::from_secs(11));
        let _ = send(
            &rig.router,
            support::get("/api/v1/cast/streams", OPERATOR_TOKEN),
        )
        .await;
        let logs = capture.0.lock().unwrap().clone();
        assert!(!logs.contains(&token), "token in logs");
        let audit = serde_json::to_string(&rig.state.audit.list(None).unwrap()).unwrap();
        assert!(!audit.contains(&token), "token in audit");
        assert!(
            audit.contains("cast_stream"),
            "creation and deletion are audited"
        );
        while let Ok(event) = events.try_recv() {
            let text = format!("{:?}", event.event);
            assert!(!text.contains(&token), "token in an event");
        }
    });
}

#[tokio::test]
async fn the_hosted_receiver_origin_is_reflected_everywhere() {
    // The hosted receiver (another origin) plays any engine: its Origin is
    // reflected on the media route, the report POST and both preflights,
    // like any Origin.
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    let hosted = "https://cast.conspect.studio";
    for (method, path) in [
        ("OPTIONS", format!("/cast/{token}/report")),
        ("OPTIONS", format!("/cast/{token}/master.m3u8")),
        ("GET", format!("/cast/{token}/master.m3u8")),
        ("GET", format!("/cast/{token}/seg-v-1-0.m4s")),
        ("GET", format!("/cast/{}/master.m3u8", "D".repeat(43))),
    ] {
        let r = send(
            &rig.router,
            public(method, &path)
                .header(header::ORIGIN, hosted)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            hosted,
            "{method} {path}"
        );
        assert_eq!(r.headers()[header::VARY], "Origin");
    }
    let r = send(
        &rig.router,
        public("POST", &format!("/cast/{token}/report"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, hosted)
            .body(Body::from("{\"v\":1,\"state\":\"playing\"}"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], hosted);
}

fn route_take(token: &str, key: &str, output: &str, feed: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/v1/routing/output/take")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", key)
        .body(Body::from(
            serde_json::to_vec(&serde_json::json!({
                "target": {"kind": "output", "output": output, "stream": "video"},
                "feed": feed,
            }))
            .unwrap(),
        ))
        .unwrap()
}

/// ABUSE-1: a principal scoped to source `a` mints a token while output-0
/// shows `a`; another operator takes output-0 to `secret-cam` through the
/// ordinary routing take. The token dies BEFORE the new feed is published:
/// its next playlist and segment requests are the generic 404, and its
/// owner's GET says why.
#[tokio::test]
async fn a_take_to_a_feed_the_owner_may_not_read_revokes_its_token() {
    let rig = rig();
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    let id = doc["id"].as_str().unwrap().to_owned();
    assert_eq!(rig.routing.bus("cast-1"), "src:a");
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    let takes_before = rig.routing.takes().len();
    let r = send(
        &rig.router,
        route_take(
            OPERATOR_TOKEN,
            "abuse-1-take",
            "output-0",
            serde_json::json!({"source": "secret-cam"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(rig.routing.takes().len(), takes_before + 1);
    assert_eq!(rig.routing.bus("cast-1"), "src:secret-cam");
    for file in ["master.m3u8", "seg-v-1-0.m4s", "init-v-1-0.mp4"] {
        let (status, body) = fetch(&rig, &format!("/cast/{token}/{file}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{file}");
        assert_eq!(body, b"not found\n", "{file}");
    }
    // The owner learns why; another principal still sees a plain 404.
    let own = send(
        &rig.router,
        support::get(&format!("/api/v1/cast/streams/{id}"), SCOPED),
    )
    .await;
    assert_eq!(own.status(), StatusCode::NOT_FOUND);
    let own = body_json(own).await;
    assert_eq!(own["type"], "/problems/cast-stream-revoked", "{own}");
    assert!(own["detail"].as_str().unwrap().contains("may not read"));
    let other = body_json(
        send(
            &rig.router,
            support::get(&format!("/api/v1/cast/streams/{id}"), OPERATOR_2),
        )
        .await,
    )
    .await;
    assert_eq!(other["type"], "/problems/not-found", "{other}");
    // Audited (without the token).
    let audit = serde_json::to_string(&rig.state.audit.list(None).unwrap()).unwrap();
    assert!(audit.contains(&id) && audit.contains("may not read"));
    assert!(!audit.contains(&token));
}

/// ABUSE-1, the positive case: an owner authorized for both feeds keeps its
/// URL across the take (ADR-0111), while a co-viewer of the same output who
/// is not authorized for the new feed loses its own.
#[tokio::test]
async fn a_take_keeps_tokens_whose_owner_may_read_the_new_feed() {
    let rig = rig();
    let (status, kept) = create(
        &rig,
        OPERATOR_2,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let (status, lost) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{lost}");
    assert_eq!(lost["output"], "output-0");
    let r = send(
        &rig.router,
        route_take(
            OPERATOR_TOKEN,
            "abuse-1-keep",
            "output-0",
            serde_json::json!({"source": "secret-cam"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let kept_token = token_of(&kept);
    for file in ["master.m3u8", "seg-v-1-0.m4s"] {
        assert_eq!(
            fetch(&rig, &format!("/cast/{kept_token}/{file}")).await.0,
            StatusCode::OK,
            "{file}"
        );
    }
    let lost_token = token_of(&lost);
    assert_eq!(
        fetch(&rig, &format!("/cast/{lost_token}/master.m3u8"))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    // Taking it back to a feed both may read revokes nothing more.
    let r = send(
        &rig.router,
        route_take(
            OPERATOR_TOKEN,
            "abuse-1-back",
            "output-0",
            serde_json::json!({"bus": "program"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(
        fetch(&rig, &format!("/cast/{kept_token}/master.m3u8"))
            .await
            .0,
        StatusCode::OK
    );
}

/// ABUSE-1: an owner whose key is revoked (it no longer resolves) loses its
/// token on the next feed change, even one to a feed anyone may read.
#[tokio::test]
async fn a_take_revokes_tokens_whose_owner_no_longer_resolves() {
    let rig = rig();
    let (status, doc) = create(
        &rig,
        FRESH,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    assert!(rig.state.api_keys.revoke("cs-fresh"));
    let r = send(
        &rig.router,
        route_take(
            OPERATOR_TOKEN,
            "abuse-1-owner",
            "output-0",
            serde_json::json!({"bus": "program"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let token = token_of(&doc);
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::NOT_FOUND
    );
}

/// ABUSE-1 backstop: a feed change no take path saw (an engine fallback
/// carried on the outcome relay) re-checks the output's tokens too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_engine_fallback_to_a_feed_the_owner_may_not_read_revokes_its_token() {
    let rig = rig();
    // cs-other may read output-1 and source `a`, but not Program.
    let (status, doc) = create(
        &rig,
        SCOPED_B,
        serde_json::json!({"output": "output-1", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    rig.routing
        .tx
        .send(OutputOutcome {
            operation_id: String::new(),
            output: "cast-2".to_owned(),
            tick: 9,
            outcome: "fallback:aux-failed".to_owned(),
            feed: Some(RoutedFeed::Program),
            audio: None,
        })
        .unwrap();
    for _ in 0..200 {
        if fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0 == StatusCode::NOT_FOUND {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the token survived a fallback to a feed its owner may not read");
}

/// ABUSE-2: every token-route response — playlist, segment, init, HEAD,
/// Range (206), 404 and report — is `Cache-Control: no-store`, so no cache
/// can answer for a token after it expired or was revoked. CORS unchanged.
#[tokio::test]
async fn token_routes_are_no_store_on_every_response() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    let req = |method: &str, file: &str, range: bool| {
        let mut r = public(method, &format!("/cast/{token}/{file}"))
            .header(header::ORIGIN, "https://cast.example");
        if range {
            r = r.header(header::RANGE, "bytes=0-99");
        }
        r.body(Body::empty()).unwrap()
    };
    for (method, file, range, status) in [
        ("GET", "master.m3u8", false, StatusCode::OK),
        ("HEAD", "master.m3u8", false, StatusCode::OK),
        ("GET", "seg-v-1-0.m4s", false, StatusCode::OK),
        ("HEAD", "seg-v-1-0.m4s", false, StatusCode::OK),
        ("GET", "seg-v-1-0.m4s", true, StatusCode::PARTIAL_CONTENT),
        ("GET", "init-v-1-0.mp4", false, StatusCode::OK),
        ("GET", "seg-v-9-9.m4s", false, StatusCode::NOT_FOUND),
        ("OPTIONS", "master.m3u8", false, StatusCode::NO_CONTENT),
    ] {
        let r = send(&rig.router, req(method, file, range)).await;
        assert_eq!(r.status(), status, "{method} {file} {range}");
        assert_eq!(
            r.headers()[header::CACHE_CONTROL],
            "no-store",
            "{method} {file} {range}"
        );
        assert_eq!(
            r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://cast.example"
        );
    }
    let r = send(&rig.router, report_req(&token, b"{}".to_vec())).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    let dead = "C".repeat(43);
    let r = send(
        &rig.router,
        public("GET", &format!("/cast/{dead}/seg-v-1-0.m4s"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
}

/// ABUSE-2: ordinary public `/hls/` mounts keep the ADR-0032 cache tiers.
#[tokio::test]
async fn public_hls_keeps_its_cache_policy() {
    use tower::ServiceExt;
    let tmp = tempfile::tempdir().unwrap();
    write_stream(tmp.path(), "hls");
    let router = multiview_output::hls::http::hls_router(tmp.path());
    let get = |path: &str| Request::builder().uri(path).body(Body::empty()).unwrap();
    let r = router.clone().oneshot(get("/master.m3u8")).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()[header::CACHE_CONTROL],
        "max-age=1, must-revalidate"
    );
    let r = router.oneshot(get("/seg-v-1-0.m4s")).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()[header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );
}

/// ABUSE-1: the cast API's own take seam (a new stream's take, the take
/// back to Program) re-checks the output's live tokens before it enqueues.
#[tokio::test]
async fn the_cast_api_take_seam_rechecks_live_tokens() {
    let rig = rig();
    let (status, doc) = create(
        &rig,
        SCOPED_B,
        serde_json::json!({"output": "output-1", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    multiview_control::cast_streams::lifecycle::submit_take(
        &rig.state,
        &multiview_control::cast_streams::lifecycle::cast_operation_id(),
        "cast-2",
        &RoutedFeed::Program,
        None,
        "cast",
    )
    .unwrap();
    assert_eq!(rig.routing.bus("cast-2"), "program");
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::NOT_FOUND
    );
}

/// Every response a token gets for the playlist, a segment and the init.
async fn statuses(rig: &Rig, token: &str) -> Vec<StatusCode> {
    let mut out = Vec::new();
    for file in ["master.m3u8", "seg-v-1-0.m4s", "init-v-1-0.mp4"] {
        out.push(fetch(rig, &format!("/cast/{token}/{file}")).await.0);
    }
    out
}

/// ABUSE-1 round 2, create racing a take: the creation authorized its owner
/// for what output-0 carried and claimed its token; a take to a feed the
/// owner may not read lands AFTER that snapshot and BEFORE the token is
/// armed. The token is never servable (not during the take, not after) and
/// the creation is refused: no token is ever minted against a stale feed.
#[tokio::test]
async fn a_create_racing_a_take_never_serves_the_new_feed() {
    let rig = rig();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (state, observed) = (rig.state.clone(), Arc::clone(&seen));
    rig.state
        .cast_streams
        .set_before_arm(Some(Arc::new(move || {
            let streams = &state.cast_streams;
            observed.lock().unwrap().push(streams.servable_on("cast-1"));
            multiview_control::cast_streams::lifecycle::submit_take(
                &state,
                &multiview_control::cast_streams::lifecycle::cast_operation_id(),
                "cast-1",
                &RoutedFeed::Source("secret-cam".to_owned()),
                None,
                "cs-op2",
            )
            .unwrap();
            observed.lock().unwrap().push(streams.servable_on("cast-1"));
        })));
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(rig.routing.bus("cast-1"), "src:secret-cam");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![0, 0],
        "servable during the take"
    );
    assert_eq!(status, StatusCode::FORBIDDEN, "{doc}");
    assert!(doc.get("path").is_none(), "{doc}");
    assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
    // Nothing of this owner is left to serve after the take either.
    let list =
        body_json(send(&rig.router, support::get("/api/v1/cast/streams", SCOPED)).await).await;
    assert_eq!(list, serde_json::json!([]), "{list}");
}

/// ABUSE-1 round 2, the benign race: a take to a feed the owner MAY read
/// lands between snapshot and arming; the creation re-checks at the new
/// generation and succeeds, and its token plays.
#[tokio::test]
async fn a_create_racing_a_readable_take_rechecks_and_plays() {
    let rig = rig();
    let state = rig.state.clone();
    rig.state
        .cast_streams
        .set_before_arm(Some(Arc::new(move || {
            multiview_control::cast_streams::lifecycle::submit_take(
                &state,
                &multiview_control::cast_streams::lifecycle::cast_operation_id(),
                "cast-1",
                &RoutedFeed::Program,
                None,
                "cs-op2",
            )
            .unwrap();
        })));
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    assert_eq!(statuses(&rig, &token).await, vec![StatusCode::OK; 3]);
}

/// ABUSE-1 round 2, fallback before relay: the engine moves output-1 to
/// Program (a fallback) and its outcome has NOT reached the control plane.
/// The first media request already sees the new generation: the owner who
/// may not read Program gets the generic 404 on every file, from the first
/// request on, while a co-viewer who may read it keeps playing (its token
/// was re-authorized synchronously on the media path). The late outcome
/// changes neither.
#[tokio::test]
async fn a_fallback_before_its_relay_is_never_served_to_an_unauthorized_owner() {
    let rig = rig();
    let (status, lost) = create(
        &rig,
        SCOPED_B,
        serde_json::json!({"output": "output-1", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lost}");
    let (status, kept) = create(&rig, OPERATOR_2, serde_json::json!({"output": "output-1"})).await;
    assert_eq!(status, StatusCode::CREATED, "{kept}");
    let (lost, kept) = (token_of(&lost), token_of(&kept));
    assert_eq!(statuses(&rig, &lost).await, vec![StatusCode::OK; 3]);
    let before = rig.state.cast_streams.generation("cast-2").unwrap();
    // The engine falls back; only its readback says so.
    rig.routing
        .live
        .lock()
        .unwrap()
        .outputs
        .get_mut("cast-2")
        .unwrap()
        .bus = "program".to_owned();
    assert_eq!(statuses(&rig, &lost).await, vec![StatusCode::NOT_FOUND; 3]);
    assert!(rig.state.cast_streams.generation("cast-2").unwrap() > before);
    assert_eq!(statuses(&rig, &kept).await, vec![StatusCode::OK; 3]);
    // The outcome arrives late: nothing changes.
    rig.routing
        .tx
        .send(OutputOutcome {
            operation_id: String::new(),
            output: "cast-2".to_owned(),
            tick: 9,
            outcome: "fallback:aux-failed".to_owned(),
            feed: Some(RoutedFeed::Program),
            audio: None,
        })
        .unwrap();
    for _ in 0..20 {
        tokio::task::yield_now().await;
        assert_eq!(statuses(&rig, &lost).await, vec![StatusCode::NOT_FOUND; 3]);
        assert_eq!(statuses(&rig, &kept).await, vec![StatusCode::OK; 3]);
    }
}

/// ABUSE-1 round 2, the positive case: an owner authorized for every feed
/// keeps playing across takes (each moves the generation; the re-check moves
/// its token forward in the same critical section), every response 200,
/// with the outcomes relayed or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_authorized_owner_keeps_playing_across_takes() {
    let rig = rig();
    let (status, doc) = create(
        &rig,
        OPERATOR_2,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    let mut last = rig.state.cast_streams.generation("cast-1").unwrap();
    // One routing take (the per-output take limiter admits one), then the
    // cast API's own take seam: both commit through the same gate.
    let r = send(
        &rig.router,
        route_take(
            OPERATOR_TOKEN,
            "keep-0",
            "output-0",
            serde_json::json!({"source": "secret-cam"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    for feed in [
        None,
        Some(RoutedFeed::Program),
        Some(RoutedFeed::Source("a".to_owned())),
    ] {
        if let Some(feed) = feed {
            multiview_control::cast_streams::lifecycle::submit_take(
                &rig.state,
                &multiview_control::cast_streams::lifecycle::cast_operation_id(),
                "cast-1",
                &feed,
                None,
                "cs-op2",
            )
            .unwrap();
        }
        let now = rig.state.cast_streams.generation("cast-1").unwrap();
        assert!(now > last, "the take moved the generation");
        last = now;
        for _ in 0..5 {
            assert_eq!(statuses(&rig, &token).await, vec![StatusCode::OK; 3]);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

const JWT_SECRET: &[u8] = b"cast-jwt-secret-shared-with-as";
const JWT_ISS: &str = "https://auth.cast.example";
const JWT_AUD: &str = "multiview";

fn jwt_rig() -> Rig {
    rig_with(|state| {
        state
            .with_jwt(
                Arc::new(multiview_control::JwtValidator::new_hs256(
                    JWT_SECRET.to_vec(),
                    JWT_ISS,
                    JWT_AUD,
                )),
                JWT_AUD,
            )
            .with_ack_clock(Arc::new(|| {
                multiview_core::time::MediaTime::from_nanos(1_800_000_000_000_000_000)
            }))
    })
}

fn jwt_for(sub: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use hmac::{KeyInit, Mac};
    let b64 = |v: &serde_json::Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap());
    let input = format!(
        "{}.{}",
        b64(&serde_json::json!({"alg": "HS256", "typ": "JWT"})),
        b64(&serde_json::json!({
            "iss": JWT_ISS, "sub": sub, "aud": [JWT_AUD],
            "exp": 1_900_000_000i64, "iat": 1_700_000_000i64,
            "x-nmos-api": {"version": "1.0", "access": {"multiview": "write"}}
        })),
    );
    let mut mac = <hmac::Hmac<sha2::Sha256> as KeyInit>::new_from_slice(JWT_SECRET).unwrap();
    mac.update(input.as_bytes());
    format!(
        "{input}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}

/// ABUSE-3: with JWT validation configured, an unscoped NATIVE API key that
/// created a stream and is then revoked does not come back as a "JWT
/// owner": its token dies on the next take and on the periodic re-check.
#[tokio::test]
async fn a_revoked_native_key_never_resolves_as_a_jwt_owner() {
    let rig = jwt_rig();
    let (status, doc) = create(&rig, FRESH, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let (status, other) = create(&rig, OPERATOR_2, serde_json::json!({"output": "output-1"})).await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    assert_eq!(
        statuses(&rig, &token_of(&other)).await,
        vec![StatusCode::OK; 3]
    );
    assert!(rig.state.api_keys.revoke("cs-fresh"));
    assert!(rig.state.api_keys.revoke("cs-op2"));
    // A take on output-0 revokes the first …
    let r = send(
        &rig.router,
        route_take(
            OPERATOR_TOKEN,
            "abuse-3-take",
            "output-0",
            serde_json::json!({"bus": "program"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(
        statuses(&rig, &token_of(&doc)).await,
        vec![StatusCode::NOT_FOUND; 3]
    );
    // … and the periodic re-check (no take) the second.
    let other = token_of(&other);
    multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
    assert_eq!(statuses(&rig, &other).await, vec![StatusCode::NOT_FOUND; 3]);
}

/// ABUSE-3, the positive case: a genuine JWT-authenticated owner (not in the
/// key store) keeps its token across a take and the periodic re-check.
#[tokio::test]
async fn a_genuine_jwt_owner_keeps_its_token() {
    let rig = jwt_rig();
    let jwt = jwt_for("jwt-caster");
    let (status, doc) = create(&rig, &jwt, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    let r = send(
        &rig.router,
        route_take(
            OPERATOR_TOKEN,
            "abuse-3-jwt",
            "output-0",
            serde_json::json!({"source": "secret-cam"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(statuses(&rig, &token).await, vec![StatusCode::OK; 3]);
    multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
    assert_eq!(statuses(&rig, &token).await, vec![StatusCode::OK; 3]);
}

/// A `POST /api/v1/cast/streams` whose JSON body is held back until
/// `release` fires; `polled` fires when axum first reads it (every header
/// extractor, the `Principal` included, has run by then).
fn held_create(
    token: &str,
    body: serde_json::Value,
    polled: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
) -> Request<Body> {
    let bytes = serde_json::to_vec(&body).unwrap();
    let stream = async_stream::stream! {
        let _ = polled.send(());
        let _ = release.await;
        yield Ok::<_, std::io::Error>(bytes);
    };
    Request::builder()
        .method("POST")
        .uri("/api/v1/cast/streams")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// ABUSE-3 round 3: provenance comes from the authentication that
/// succeeded, never from a later re-verification. A native key passes
/// `Principal` extraction, is revoked while its request body is still in
/// flight, and the handler then runs with JWT configured: the stream is
/// never recorded as a JWT owner, so it fails closed (refused, or revoked
/// on the next re-check) instead of living on with the revoked key's grants.
#[tokio::test]
async fn a_key_revoked_mid_request_is_never_recorded_as_a_jwt_owner() {
    let rig = jwt_rig();
    let (polled_tx, polled_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let request = held_create(
        FRESH,
        serde_json::json!({"output": "output-0"}),
        polled_tx,
        release_rx,
    );
    let router = rig.router.clone();
    let call = tokio::spawn(async move { send(&router, request).await });
    polled_rx.await.unwrap();
    assert!(rig.state.api_keys.revoke("cs-fresh"));
    release_tx.send(()).unwrap();
    let response = call.await.unwrap();
    let status = response.status();
    let doc: serde_json::Value =
        serde_json::from_slice(&body_bytes(response).await).unwrap_or_default();
    multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
    if status == StatusCode::CREATED {
        assert_eq!(
            statuses(&rig, &token_of(&doc)).await,
            vec![StatusCode::NOT_FOUND; 3],
            "a revoked native key resurrected as a JWT owner"
        );
    }
    assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0, "{doc}");
}

/// The request seam of ABUSE-1 round 3: pause the next `/cast/<token>/…`
/// media request after its authorization and before the file is opened.
/// Returns (paused, resume).
fn pause_media(
    rig: &Rig,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    rig.state
        .cast_streams
        .set_before_open(Some((paused_tx, resume_rx)));
    (paused_rx, resume_tx)
}

/// Overwrite output `id`'s files the way the packager does (a new file
/// renamed over the name) with bytes tagged `tag`.
fn republish(rig: &Rig, id: &str, tag: &str) {
    let dir = rig.dir.path().join(id);
    for (name, bytes) in [
        ("master.m3u8", format!("#EXTM3U\n#{tag}\n").into_bytes()),
        ("seg-v-1-0.m4s", tag.as_bytes().repeat(100)),
        ("init-v-1-0.mp4", tag.as_bytes().to_vec()),
    ] {
        let tmp = dir.join(format!("{name}.tmp"));
        std::fs::write(&tmp, bytes).unwrap();
        std::fs::rename(&tmp, dir.join(name)).unwrap();
    }
}

/// ABUSE-1 round 3, request in flight: a media request passed its
/// authorization and is paused before it opens the file; a take to a feed
/// its owner may not read revokes the owner and the output publishes the
/// restricted media. Resumed, the request answers the generic 404 and never
/// a byte of the restricted feed, for playlists, segments and init.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_in_flight_across_a_revoking_take_never_serves_its_bytes() {
    for file in ["master.m3u8", "seg-v-1-0.m4s", "init-v-1-0.mp4"] {
        let rig = rig();
        let (status, doc) = create(
            &rig,
            SCOPED,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        let token = token_of(&doc);
        let (paused, resume) = pause_media(&rig);
        let router = rig.router.clone();
        let path = format!("/cast/{token}/{file}");
        let call = tokio::spawn(async move {
            let response = send(&router, public("GET", &path).body(Body::empty()).unwrap()).await;
            (response.status(), body_bytes(response).await)
        });
        paused.await.unwrap();
        let r = send(
            &rig.router,
            route_take(
                OPERATOR_TOKEN,
                "abuse-1-in-flight",
                "output-0",
                serde_json::json!({"source": "secret-cam"}),
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::ACCEPTED);
        republish(&rig, "cast-1", "RESTRICTED");
        resume.send(()).unwrap();
        let (status, body) = call.await.unwrap();
        assert_eq!(status, StatusCode::NOT_FOUND, "{file}");
        assert_eq!(body, b"not found\n", "{file}");
    }
}

/// ABUSE-1 round 3, the positive case: an owner authorized for the new
/// feed, paused the same way across the same take, is served (the new
/// media, which it may read).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_authorized_request_in_flight_across_a_take_is_served() {
    for file in ["master.m3u8", "seg-v-1-0.m4s", "init-v-1-0.mp4"] {
        let rig = rig();
        let (status, doc) = create(
            &rig,
            OPERATOR_2,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        let token = token_of(&doc);
        let (paused, resume) = pause_media(&rig);
        let router = rig.router.clone();
        let path = format!("/cast/{token}/{file}");
        let call = tokio::spawn(async move {
            let response = send(&router, public("GET", &path).body(Body::empty()).unwrap()).await;
            (response.status(), body_bytes(response).await)
        });
        paused.await.unwrap();
        let r = send(
            &rig.router,
            route_take(
                OPERATOR_TOKEN,
                "abuse-1-in-flight-ok",
                "output-0",
                serde_json::json!({"source": "secret-cam"}),
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::ACCEPTED);
        republish(&rig, "cast-1", "NEWFEED");
        resume.send(()).unwrap();
        let (status, body) = call.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{file}");
        assert!(
            String::from_utf8_lossy(&body).contains("NEWFEED"),
            "{file}: {body:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// #418 review ABUSE-1 / ABUSE-2: a cast stream carries its output's subtitle
// slots and discrete audio tracks, so its token needs Read on them too.
// ---------------------------------------------------------------------------

/// [`DOC`] with cast-1 (output-0) carrying `slots` (TOML appended to its
/// table) and `extra` appended to the document.
fn doc_with(slots: &str, extra: &str) -> String {
    let anchor = "id = \"cast-1\"\ncodec = \"h264\"\n";
    assert!(DOC.contains(anchor));
    format!(
        "{}{extra}",
        DOC.replacen(anchor, &format!("{anchor}{slots}"), 1)
    )
}

/// cast-1 with one subtitle slot patched to `source`.
fn subtitle_doc(source: &str) -> String {
    doc_with(
        &format!(
            "[[outputs.slots.subtitle]]\nformat = \"webvtt\"\nlanguage = \"en\"\nsource = \"{source}\"\n"
        ),
        "",
    )
}

/// A discrete track `secret-trk` routed from `secret-cam`.
const SECRET_TRACK: &str = r#"
[audio]
sample_rate_hz = 48000
[[audio.routes]]
input_id = "secret-cam"
channels = { kind = "stereo" }
target_track = "secret-trk"
"#;

fn subtitle_take(token: &str, key: &str, source: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/v1/patch/take")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", key)
        .body(Body::from(
            serde_json::to_vec(&serde_json::json!({"crosspoints": [{
                "plane": "subtitle",
                "destination": {"output": "output-0", "slot": 0},
                "source": source,
            }]}))
            .unwrap(),
        ))
        .unwrap()
}

/// ABUSE-1: an owner who may not read the subtitle slot's source gets no
/// token — from the accepted config, and from the engine's live route table
/// when it differs (the readback wins).
#[tokio::test]
async fn create_is_refused_when_the_owner_may_not_read_a_subtitle_source() {
    let rig = rig_doc(&subtitle_doc("secret-cam"), |s| s);
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{doc}");
    assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
    // An owner who may read it is served.
    let (status, doc) = create(
        &rig,
        OPERATOR_2,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");

    // Config says `a` (readable), the run's live table says `secret-cam`.
    let rig = rig_doc(&subtitle_doc("a"), |s| s);
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("secret-cam".to_owned())]);
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{doc}");
}

/// ABUSE-1: a subtitle re-patch through `/patch/take` to a source the
/// owner may not read revokes the token BEFORE the engine swaps the route
/// table (no cue of it can be published to it); the owner's GET says why.
#[tokio::test]
async fn a_subtitle_repatch_to_an_unreadable_source_revokes_before_the_swap() {
    let rig = rig_doc(&subtitle_doc("a"), |s| s);
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("a".to_owned())]);
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    let id = doc["id"].as_str().unwrap().to_owned();
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (state, observed) = (rig.state.clone(), Arc::clone(&seen));
    *rig.routing.on_subtitle_take.lock().unwrap() = Some(Box::new(move || {
        observed
            .lock()
            .unwrap()
            .push(state.cast_streams.servable_on("cast-1"));
    }));
    let r = send(
        &rig.router,
        subtitle_take(
            OPERATOR_TOKEN,
            "abuse-1-subs",
            serde_json::json!({"source": "secret-cam"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(*seen.lock().unwrap(), vec![0], "servable at the swap");
    assert_eq!(
        rig.routing.subtitles.lock().unwrap()["cast-1"],
        vec![Some("secret-cam".to_owned())]
    );
    for file in ["master.m3u8", "seg-v-1-0.m4s"] {
        let (status, body) = fetch(&rig, &format!("/cast/{token}/{file}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{file}");
        assert_eq!(body, b"not found\n", "{file}");
    }
    let own = body_json(
        send(
            &rig.router,
            support::get(&format!("/api/v1/cast/streams/{id}"), SCOPED),
        )
        .await,
    )
    .await;
    assert_eq!(own["type"], "/problems/cast-stream-revoked", "{own}");
}

/// ABUSE-1, the positive case: an owner who may read the new subtitle
/// source keeps playing across the re-patch, while a co-viewer who may not
/// loses its token.
#[tokio::test]
async fn a_subtitle_repatch_keeps_tokens_whose_owner_may_read_the_new_source() {
    let rig = rig_doc(&subtitle_doc("a"), |s| s);
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("a".to_owned())]);
    let (status, doc) = create(
        &rig,
        OPERATOR_2,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let keeps = token_of(&doc);
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let loses = token_of(&doc);
    let generation = rig.state.cast_streams.generation("cast-1").unwrap();
    let r = send(
        &rig.router,
        subtitle_take(
            OPERATOR_TOKEN,
            "abuse-1-subs-ok",
            serde_json::json!({"source": "secret-cam"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert!(rig.state.cast_streams.generation("cast-1").unwrap() > generation);
    assert_eq!(
        fetch(&rig, &format!("/cast/{keeps}/master.m3u8")).await.0,
        StatusCode::OK
    );
    assert_eq!(
        fetch(&rig, &format!("/cast/{loses}/master.m3u8")).await.0,
        StatusCode::NOT_FOUND
    );
    // Unpatching (`none`) needs nothing: the remaining token keeps playing.
    let r = send(
        &rig.router,
        subtitle_take(
            OPERATOR_TOKEN,
            "abuse-1-subs-none",
            serde_json::json!("none"),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(
        fetch(&rig, &format!("/cast/{keeps}/master.m3u8")).await.0,
        StatusCode::OK
    );
}

/// ABUSE-1: a subtitle route the engine swapped without a commit (seen
/// only on its readback) is re-authorized by the media barrier before
/// anything is served, even though the picture did not change.
#[tokio::test]
async fn the_media_barrier_rechecks_a_subtitle_route_seen_on_the_readback() {
    let rig = rig_doc(&subtitle_doc("a"), |s| s);
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("a".to_owned())]);
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("secret-cam".to_owned())]);
    let (status, body) = fetch(&rig, &format!("/cast/{token}/sub0-1-0.vtt")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, b"not found\n");
    assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
}

/// ABUSE-1: a media request in flight (authorized, paused before opening
/// its file) across a revoking subtitle re-patch never serves its bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_in_flight_across_a_revoking_subtitle_repatch_is_not_served() {
    let rig = rig_doc(&subtitle_doc("a"), |s| s);
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("a".to_owned())]);
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    let (paused, resume) = pause_media(&rig);
    let router = rig.router.clone();
    let path = format!("/cast/{token}/master.m3u8");
    let call = tokio::spawn(async move {
        let response = send(&router, public("GET", &path).body(Body::empty()).unwrap()).await;
        (response.status(), body_bytes(response).await)
    });
    paused.await.unwrap();
    let r = send(
        &rig.router,
        subtitle_take(
            OPERATOR_TOKEN,
            "abuse-1-subs-flight",
            serde_json::json!({"source": "secret-cam"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    resume.send(()).unwrap();
    let (status, body) = call.await.unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, b"not found\n");
}

/// ABUSE-2: a discrete track the stream packages (an explicit audio slot,
/// or `auto`) needs Read on the track and its route input; the routed audio
/// (`follow`) is not the whole rendition set.
#[tokio::test]
async fn create_is_refused_when_the_owner_may_not_read_a_carried_audio_track() {
    let slots = "[[outputs.slots.audio]]\n[[outputs.slots.audio]]\ntrack = \"secret-trk\"\n";
    let auto = "audio = { mode = \"auto\" }\n";
    for carried in [slots, auto] {
        let rig = rig_doc(&doc_with(carried, SECRET_TRACK), |s| s);
        let (status, doc) = create(
            &rig,
            SCOPED,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{carried}: {doc}");
        assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
        let (status, doc) = create(
            &rig,
            OPERATOR_2,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{carried}: {doc}");
        let token = token_of(&doc);
        assert_eq!(
            fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
            StatusCode::OK
        );
    }
    // A program-only cast output declaring no track selection is unaffected.
    let rig = rig_doc(&doc_with("", SECRET_TRACK), |s| s);
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
}

/// ABUSE-2: a video take on an output carrying a private track keeps
/// requiring it (the closure is complete on every re-check).
#[tokio::test]
async fn a_take_rechecks_the_carried_audio_tracks() {
    let slots = "[[outputs.slots.audio]]\n[[outputs.slots.audio]]\ntrack = \"secret-trk\"\n";
    let rig = rig_doc(&doc_with(slots, SECRET_TRACK), |s| s);
    let (status, doc) = create(
        &rig,
        OPERATOR_2,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    let r = send(
        &rig.router,
        route_take(
            OPERATOR_TOKEN,
            "abuse-2-take",
            "output-0",
            serde_json::json!({"source": "secret-cam"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
}

// ---------------------------------------------------------------------------
// #418 review ABUSE-1-R2 / ABUSE-2-R2: an output PUT that changes a cast
// output's subtitle or audio slots is restart-pending, while the running
// sink keeps packaging the run's renditions. The token closure covers both.
// ---------------------------------------------------------------------------

/// PUT output-0 (cast-1) with its body edited by `edit` (restart-pending:
/// the run keeps what it started with).
async fn put_cast_1(rig: &Rig, edit: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>)) {
    let r = send(
        &rig.router,
        support::get("/api/v1/outputs/output-0", ADMIN_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let etag = r.headers()[header::ETAG].to_str().unwrap().to_owned();
    let current = body_json(r).await;
    let mut body = current["body"].as_object().unwrap().clone();
    edit(&mut body);
    let r = send(
        &rig.router,
        support::put_json(
            "/api/v1/outputs/output-0",
            ADMIN_TOKEN,
            Some(&etag),
            &serde_json::json!({"name": current["name"], "body": body}),
        ),
    )
    .await;
    let status = r.status();
    assert_eq!(status, StatusCode::OK, "{}", body_json(r).await);
}

/// Drop the output's slots (subtitle and audio) and its audio selection.
fn drop_slots(body: &mut serde_json::Map<String, serde_json::Value>) {
    body.remove("slots");
    body.remove("audio");
}

/// ABUSE-1-R2: a restart-pending PUT removing a private subtitle slot does
/// not hide it — whether the run reports its live table or not.
#[tokio::test]
async fn a_restart_pending_subtitle_slot_removal_still_needs_its_source() {
    for live in [false, true] {
        let rig = rig_doc(&subtitle_doc("secret-cam"), |s| s);
        if live {
            rig.routing
                .subtitles
                .lock()
                .unwrap()
                .insert("cast-1".to_owned(), vec![Some("secret-cam".to_owned())]);
        }
        put_cast_1(&rig, drop_slots).await;
        let (status, doc) = create(
            &rig,
            SCOPED,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "live={live}: {doc}");
        assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
        let (status, doc) = create(
            &rig,
            OPERATOR_2,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "live={live}: {doc}");
    }
}

/// ABUSE-1-R2: the media barrier re-authorizes against the COMPLETE live
/// table even when the accepted output no longer declares the slot: a live
/// swap to a private source after a restart-pending removal revokes.
#[tokio::test]
async fn the_media_barrier_revokes_on_a_live_slot_the_accepted_config_removed() {
    let rig = rig_doc(&subtitle_doc("a"), |s| s);
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("a".to_owned())]);
    let (status, doc) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    put_cast_1(&rig, drop_slots).await;
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("secret-cam".to_owned())]);
    let (status, body) = fetch(&rig, &format!("/cast/{token}/sub0-1-0.vtt")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, b"not found\n");
    assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
}

/// ABUSE-2-R2: a restart-pending PUT making the output program-only does
/// not hide the private discrete track the running sink still packages —
/// explicit `slots.audio` and `auto` selection alike.
#[tokio::test]
async fn a_restart_pending_audio_change_still_needs_the_running_tracks() {
    let slots = "[[outputs.slots.audio]]\n[[outputs.slots.audio]]\ntrack = \"secret-trk\"\n";
    let auto = "audio = { mode = \"auto\" }\n";
    for carried in [slots, auto] {
        let rig = rig_doc(&doc_with(carried, SECRET_TRACK), |s| s);
        put_cast_1(&rig, drop_slots).await;
        let (status, doc) = create(
            &rig,
            SCOPED,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{carried}: {doc}");
        assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
        let (status, doc) = create(
            &rig,
            OPERATOR_2,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{carried}: {doc}");
    }
}

/// ABUSE-2-R2 / ABUSE-1-R2: an existing token whose owner loses Read on a
/// private track or subtitle source the RUN still publishes is revoked by
/// the re-check (and the media barrier then refuses it), although the
/// accepted config no longer declares the dependency.
#[tokio::test]
async fn a_recheck_revokes_on_running_dependencies_the_accepted_config_dropped() {
    let slots = "[[outputs.slots.audio]]\n[[outputs.slots.audio]]\ntrack = \"secret-trk\"\n";
    let docs = [
        doc_with(slots, SECRET_TRACK),
        doc_with("audio = { mode = \"auto\" }\n", SECRET_TRACK),
        subtitle_doc("secret-cam"),
    ];
    for doc in &docs {
        let rig = rig_doc(doc, |s| s);
        let (status, created) = create(
            &rig,
            FRESH,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let token = token_of(&created);
        put_cast_1(&rig, drop_slots).await;
        assert!(rig.state.api_keys.set_principal(
            "cs-fresh",
            Principal {
                key_id: "cs-fresh".to_owned(),
                role: Role::Operator,
                scoped_object_ids: Some(vec!["output-0".to_owned(), "a".to_owned()]),
                scoped_output_ids: Some(vec!["output-0".to_owned(), "program:main".to_owned()]),
                scoped_discovery_domains: None,
            },
        ));
        multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
        let (status, body) = fetch(&rig, &format!("/cast/{token}/master.m3u8")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{doc}");
        assert_eq!(body, b"not found\n");
    }
}

// ---------------------------------------------------------------------------
// #418 review ABUSE-STORE-R3: a store-only run (no boot model) keeps a
// run-bound view of what its cast outputs package — the start document
// snapshotted when the cast engine attaches — so a restart-pending output
// PUT cannot hide a running dependency; without any run view the closure
// fails closed.
// ---------------------------------------------------------------------------

/// The carried-dependency documents: explicit `slots.audio` track, `auto`
/// selection, a private subtitle slot.
fn store_only_docs() -> [String; 3] {
    let slots = "[[outputs.slots.audio]]\n[[outputs.slots.audio]]\ntrack = \"secret-trk\"\n";
    [
        doc_with(slots, SECRET_TRACK),
        doc_with("audio = { mode = \"auto\" }\n", SECRET_TRACK),
        subtitle_doc("secret-cam"),
    ]
}

/// ABUSE-STORE-R3: in a store-only run, a restart-pending PUT dropping a
/// private explicit track, the `auto` selection or a subtitle slot before
/// the first token does not let a principal without Read on it create one
/// (no live subtitle table: the run's slot sources stand in, never empty).
#[tokio::test]
async fn a_store_only_restart_pending_removal_still_needs_the_running_dependencies() {
    for doc in &store_only_docs() {
        let rig = rig_mode(doc, Mode::StoreOnly, |s| s);
        assert!(rig.state.boot_model.is_none());
        assert!(rig.state.cast_run.is_some());
        put_cast_1(&rig, drop_slots).await;
        let (status, created) = create(
            &rig,
            SCOPED,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{doc}: {created}");
        assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
        let (status, created) = create(
            &rig,
            OPERATOR_2,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}: {created}");
    }
}

/// ABUSE-STORE-R3: in a store-only run, an existing token whose owner loses
/// Read on a dependency the RUN still packages is revoked by the re-check
/// and then refused at the media barrier, although a restart-pending PUT
/// dropped it from the accepted stores.
#[tokio::test]
async fn a_store_only_recheck_revokes_on_running_dependencies_the_put_dropped() {
    for doc in &store_only_docs() {
        let rig = rig_mode(doc, Mode::StoreOnly, |s| s);
        let (status, created) = create(
            &rig,
            FRESH,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let token = token_of(&created);
        put_cast_1(&rig, drop_slots).await;
        assert_eq!(
            fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
            StatusCode::OK,
            "{doc}"
        );
        assert!(rig.state.api_keys.set_principal(
            "cs-fresh",
            Principal {
                key_id: "cs-fresh".to_owned(),
                role: Role::Operator,
                scoped_object_ids: Some(vec!["output-0".to_owned(), "a".to_owned()]),
                scoped_output_ids: Some(vec!["output-0".to_owned(), "program:main".to_owned()]),
                scoped_discovery_domains: None,
            },
        ));
        multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
        let (status, body) = fetch(&rig, &format!("/cast/{token}/master.m3u8")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{doc}");
        assert_eq!(body, b"not found\n");
        assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
    }
}

/// ABUSE-STORE-R3: in a store-only run, a live subtitle swap to a private
/// source after the restart-pending removal is caught by the media barrier.
#[tokio::test]
async fn a_store_only_media_barrier_revokes_on_a_live_slot_the_put_removed() {
    let rig = rig_mode(&subtitle_doc("a"), Mode::StoreOnly, |s| s);
    let (status, created) = create(
        &rig,
        SCOPED,
        serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = token_of(&created);
    put_cast_1(&rig, drop_slots).await;
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("secret-cam".to_owned())]);
    let (status, body) = fetch(&rig, &format!("/cast/{token}/sub0-1-0.vtt")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, b"not found\n");
    assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
}

/// ABUSE-STORE-R3: with no run-bound view at all (no start document, no
/// boot model) what the cast output packages cannot be established:
/// creation fails closed, even for an unscoped operator.
#[tokio::test]
async fn without_a_run_view_cast_creation_fails_closed() {
    let rig = rig_mode(&subtitle_doc("a"), Mode::Bare, |s| s);
    assert!(rig.state.cast_run.is_none());
    for key in [SCOPED, OPERATOR_2] {
        let (status, created) = create(
            &rig,
            key,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{created}");
        assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
    }
}

// ---------------------------------------------------------------------------
// #418 review ABUSE-HISTORY-R4: the media of a superseded feed (retained
// segments and `.vtt` files, listed or not) stays servable for a while after
// a take or a subtitle re-patch, so the gate keeps that feed's grants for
// `MEDIA_RETENTION_MS` after an outcome settles a newer one.
// ---------------------------------------------------------------------------

/// The accepted subtitle slot sources of cast-1.
fn accepted_subtitles(rig: &Rig) -> Vec<Option<String>> {
    let config: MultiviewConfig = serde_json::from_value(
        multiview_control::boot_model::current_desired_config(&rig.state).unwrap(),
    )
    .unwrap();
    config
        .outputs
        .iter()
        .find(|o| o.id() == "cast-1")
        .and_then(|o| o.slots())
        .map(|s| s.subtitle.iter().map(|s| s.source.clone()).collect())
        .unwrap_or_default()
}

/// Wait until the relay has handled the outcome of operation `op`.
async fn settled(events: &mut multiview_engine::EventSubscription<Event>, op: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("the take's outcome is relayed")
            .unwrap();
        if let Event::RouteOutput(outcome) = event.event.as_ref() {
            if outcome.operation_id == op {
                return;
            }
        }
    }
}

/// A take of output-0 to `feed` by an operator, waited until settled.
async fn take_settled(rig: &Rig, key: &str, feed: serde_json::Value) {
    let mut events = rig.state.engine.subscribe();
    let r = send(
        &rig.router,
        route_take(OPERATOR_TOKEN, key, "output-0", feed),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let op = body_json(r).await["operation_id"]
        .as_str()
        .unwrap()
        .to_owned();
    settled(&mut events, &op).await;
}

/// A private-to-public subtitle re-patch (secret-cam → a) of output-0 on
/// a rig whose run samples secret-cam, persisted, then an ordinary take of
/// output-0 to source `a` whose outcome settles: the subtitle commit is gone
/// from the gate, but secret-cam's cues stay servable.
async fn repatched_then_settled(rig: &Rig) {
    let r = send(
        &rig.router,
        subtitle_take(
            OPERATOR_TOKEN,
            "history-subs",
            serde_json::json!({"source": "a"}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    for _ in 0..500 {
        if accepted_subtitles(rig) == vec![Some("a".to_owned())] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(accepted_subtitles(rig), vec![Some("a".to_owned())]);
    assert_eq!(
        rig.routing.subtitles.lock().unwrap()["cast-1"],
        vec![Some("a".to_owned())]
    );
    take_settled(rig, "history-take", serde_json::json!({"source": "a"})).await;
    assert_eq!(rig.routing.bus("cast-1"), "src:a");
}

fn subtitle_history_rig() -> Rig {
    let rig = rig_doc(&subtitle_doc("secret-cam"), |s| s);
    rig.routing
        .subtitles
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), vec![Some("secret-cam".to_owned())]);
    rig
}

/// Keep `token` live across `total` of clock time (playlist fetches every
/// 30 s refresh its idle expiry).
async fn advance_keeping(rig: &Rig, token: &str, total: Duration) {
    let step = Duration::from_secs(30);
    let mut left = total;
    while !left.is_zero() {
        let d = left.min(step);
        rig.advance(d);
        left -= d;
        assert_eq!(
            fetch(rig, &format!("/cast/{token}/master.m3u8")).await.0,
            StatusCode::OK
        );
    }
}

fn retention() -> Duration {
    Duration::from_millis(multiview_control::cast_streams::MEDIA_RETENTION_MS)
}

/// ABUSE-HISTORY-R4 (the reviewer's scenario): an administrator's stream
/// plays output-0 with private subtitle source secret-cam; an operator
/// re-patches the subtitles to public `a` and takes the output to source
/// `a`, and that outcome settles. A new principal allowed the output, Program
/// and `a` but not secret-cam is refused while secret-cam's `.vtt` files
/// may still be served, then admitted once the retention passed. The
/// administrator's own token is never revoked by the history.
#[tokio::test]
async fn a_new_token_is_refused_while_a_superseded_private_subtitle_source_stays_servable() {
    let rig = subtitle_history_rig();
    let (status, admin) =
        create(&rig, ADMIN_TOKEN, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{admin}");
    let admin = token_of(&admin);
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "secret-cam on air: {doc}");
    repatched_then_settled(&rig).await;
    assert_eq!(
        fetch(&rig, &format!("/cast/{admin}/master.m3u8")).await.0,
        StatusCode::OK
    );
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "retained secret-cam cues: {doc}"
    );
    advance_keeping(
        &rig,
        &admin,
        retention().checked_sub(Duration::from_secs(1)).unwrap(),
    )
    .await;
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "just before the retention: {doc}"
    );
    advance_keeping(&rig, &admin, Duration::from_secs(1)).await;
    // The sink is stalled (9 segments, as when superseded): the retention
    // alone never expires the history (ABUSE-HISTORY-R4, round 5).
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "stalled sink: {doc}");
    advance_keeping(&rig, &admin, Duration::from_secs(600)).await;
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "still stalled: {doc}");
    // 20 more segments: the oldest retained file may still be of that era.
    rig.cast.set_segments("cast-1", 9 + 20);
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "one file left: {doc}");
    // 21: every file of the superseded era is retired.
    rig.cast.set_segments("cast-1", 9 + 21);
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "sink replaced it: {doc}");
    let scoped = token_of(&doc);
    assert_eq!(
        fetch(&rig, &format!("/cast/{scoped}/master.m3u8")).await.0,
        StatusCode::OK
    );
}

/// ABUSE-HISTORY-R4, the video case: after a take from private
/// `secret-cam` to public `a` settles, its retained segments may still be
/// served: a principal without secret-cam gets no token until the retention
/// passed.
#[tokio::test]
async fn a_new_token_is_refused_while_a_superseded_private_video_feed_stays_servable() {
    let rig = rig();
    let (status, admin) = create(
        &rig,
        ADMIN_TOKEN,
        serde_json::json!({"output": "output-0", "feed": {"source": "secret-cam"}}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{admin}");
    let admin = token_of(&admin);
    assert_eq!(rig.routing.bus("cast-1"), "src:secret-cam");
    take_settled(&rig, "history-video", serde_json::json!({"source": "a"})).await;
    assert_eq!(rig.routing.bus("cast-1"), "src:a");
    assert_eq!(
        fetch(&rig, &format!("/cast/{admin}/master.m3u8")).await.0,
        StatusCode::OK
    );
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "retained secret-cam segments: {doc}"
    );
    advance_keeping(&rig, &admin, retention()).await;
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "stalled sink: {doc}");
    rig.cast.set_segments("cast-1", 9 + 21);
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "retention over, sink replaced: {doc}"
    );
}

/// ABUSE-HISTORY-R4: an existing token whose owner is re-scoped off the
/// superseded private source while its media is still servable is revoked
/// by the re-check (under the CURRENT grants, history included).
#[tokio::test]
async fn a_recheck_within_the_retention_revokes_an_owner_who_lost_the_superseded_source() {
    let rig = subtitle_history_rig();
    let (status, created) = create(&rig, FRESH, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let token = token_of(&created);
    repatched_then_settled(&rig).await;
    // The take and the re-check under unchanged grants keep it.
    multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    assert!(rig.state.api_keys.set_principal(
        "cs-fresh",
        Principal {
            key_id: "cs-fresh".to_owned(),
            role: Role::Operator,
            scoped_object_ids: Some(vec![
                "output-0".to_owned(),
                "a".to_owned(),
                "me1".to_owned(),
            ]),
            scoped_output_ids: Some(vec!["output-0".to_owned(), "program:main".to_owned()]),
            scoped_discovery_domains: None,
        },
    ));
    multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
    let (status, body) = fetch(&rig, &format!("/cast/{token}/master.m3u8")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, b"not found\n");
}

/// ABUSE-HISTORY-R4 (round 5): a new file generation (a new activation or
/// packager: new names, the old ones purged and never served) retires the
/// superseded media once the retention elapsed, however few segments.
#[tokio::test]
async fn a_new_sink_generation_expires_the_history_after_the_retention() {
    let rig = subtitle_history_rig();
    let (status, admin) =
        create(&rig, ADMIN_TOKEN, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{admin}");
    let admin = token_of(&admin);
    repatched_then_settled(&rig).await;
    write_generation(&rig, "cast-1", 2);
    rig.cast.set_generation("cast-1", 2);
    rig.cast.set_segments("cast-1", 1);
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "within the retention: {doc}");
    advance_keeping(&rig, &admin, retention()).await;
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "new generation: {doc}");
    assert_eq!(rig.state.cast_streams.history_len("cast-1"), 0);
}

/// ABUSE-HISTORY-R4 (round 5): with the engine status unavailable nothing
/// superseded is forgotten (fail closed), even when the sink did replace
/// it; once the status is back and proves it, the history goes.
#[tokio::test]
async fn an_unavailable_sink_status_keeps_the_history() {
    let rig = subtitle_history_rig();
    let (status, admin) =
        create(&rig, ADMIN_TOKEN, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{admin}");
    let admin = token_of(&admin);
    repatched_then_settled(&rig).await;
    let kept = rig.state.cast_streams.history_len("cast-1");
    assert!(kept > 0);
    advance_keeping(&rig, &admin, retention()).await;
    rig.cast.set_segments("cast-1", 9 + 21);
    rig.cast.hidden.store(true, Ordering::SeqCst);
    multiview_control::cast_streams::lifecycle::sweep_now(&rig.state);
    multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
    assert_eq!(
        rig.state.cast_streams.history_len("cast-1"),
        kept,
        "status unavailable: kept"
    );
    rig.cast.hidden.store(false, Ordering::SeqCst);
    multiview_control::cast_streams::lifecycle::sweep_now(&rig.state);
    assert_eq!(rig.state.cast_streams.history_len("cast-1"), 0);
}

/// Write a minimal stream of file generation `generation` into `id`'s dir.
fn write_generation(rig: &Rig, id: &str, generation: u64) {
    let dir = rig.dir.path().join(id);
    std::fs::write(dir.join(format!("seg-v-{generation}-0.m4s")), b"new-seg").unwrap();
    std::fs::write(dir.join(format!("init-v-{generation}-0.mp4")), b"new-init").unwrap();
    std::fs::write(
        dir.join(format!("sub0-{generation}-0.vtt")),
        "WEBVTT\n\nnew\n",
    )
    .unwrap();
}

/// ABUSE-HISTORY-R4 (round 5), defence in depth: a file of another
/// generation than the output's current one (left by a best-effort purge)
/// is the generic 404 even for a valid token; the current one is served,
/// playlists always.
#[tokio::test]
async fn a_stale_generation_file_is_never_served() {
    let rig = rig();
    let (status, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    std::fs::write(
        rig.dir.path().join("cast-1").join("sub0-1-0.vtt"),
        "WEBVTT\n\nold\n",
    )
    .unwrap();
    for file in ["seg-v-1-0.m4s", "init-v-1-0.mp4", "sub0-1-0.vtt"] {
        assert_eq!(
            fetch(&rig, &format!("/cast/{token}/{file}")).await.0,
            StatusCode::OK,
            "{file}"
        );
    }
    write_generation(&rig, "cast-1", 2);
    rig.cast.set_generation("cast-1", 2);
    for file in ["seg-v-1-0.m4s", "init-v-1-0.mp4", "sub0-1-0.vtt"] {
        let (status, body) = fetch(&rig, &format!("/cast/{token}/{file}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "stale {file}");
        assert_eq!(body, b"not found\n");
    }
    for file in [
        "seg-v-2-0.m4s",
        "init-v-2-0.mp4",
        "sub0-2-0.vtt",
        "master.m3u8",
    ] {
        assert_eq!(
            fetch(&rig, &format!("/cast/{token}/{file}")).await.0,
            StatusCode::OK,
            "{file}"
        );
    }
}

/// #418 review r7: a disabled output (its stream files could not be
/// removed) serves nothing, not even to a valid token at the current
/// generation: every media path is the generic 404.
#[tokio::test]
async fn a_disabled_output_serves_nothing_to_a_valid_token() {
    let rig = rig();
    let (status, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    for file in ["master.m3u8", "seg-v-1-0.m4s", "init-v-1-0.mp4"] {
        assert_eq!(
            fetch(&rig, &format!("/cast/{token}/{file}")).await.0,
            StatusCode::OK,
            "{file}"
        );
    }
    // Even while the status still reads active (the gate deactivates on
    // disable, but the flag alone suffices).
    rig.cast.disabled.store(true, Ordering::SeqCst);
    for file in ["master.m3u8", "seg-v-1-0.m4s", "init-v-1-0.mp4"] {
        let (status, body) = fetch(&rig, &format!("/cast/{token}/{file}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{file}");
        assert_eq!(body, b"not found\n");
    }
}

/// #418 review r7: while the output is disabled, a generation change (or
/// an inactive status) never expires the superseded grants: the old
/// generation's files may be left on disk.
#[tokio::test]
async fn a_generation_change_on_a_disabled_output_keeps_the_history() {
    let rig = subtitle_history_rig();
    let (status, admin) =
        create(&rig, ADMIN_TOKEN, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{admin}");
    let admin = token_of(&admin);
    repatched_then_settled(&rig).await;
    let kept = rig.state.cast_streams.history_len("cast-1");
    assert!(kept > 0);
    advance_keeping(&rig, &admin, retention()).await;
    rig.cast.disabled.store(true, Ordering::SeqCst);
    rig.cast.set_generation("cast-1", 2);
    rig.cast.set_segments("cast-1", 9 + 21);
    multiview_control::cast_streams::lifecycle::sweep_now(&rig.state);
    multiview_control::cast_streams::lifecycle::recheck_now(&rig.state);
    assert_eq!(
        rig.state.cast_streams.history_len("cast-1"),
        kept,
        "disabled: kept"
    );
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "disabled: {doc}");
    rig.cast
        .state
        .lock()
        .unwrap()
        .insert("cast-1".to_owned(), (false, 3));
    multiview_control::cast_streams::lifecycle::sweep_now(&rig.state);
    assert_eq!(
        rig.state.cast_streams.history_len("cast-1"),
        kept,
        "disabled and inactive: kept"
    );
}

// ---------------------------------------------------------------- ADR-0114 slice 2: the ladder route

fn ladder_req(token: &str, body: &serde_json::Value) -> Request<Body> {
    ladder_raw(token, serde_json::to_vec(body).unwrap())
}

fn ladder_raw(token: &str, body: Vec<u8>) -> Request<Body> {
    public("POST", &format!("/cast/{token}/ladder"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, "https://cast.conspect.studio")
        .body(Body::from(body))
        .unwrap()
}

fn probe_body() -> serde_json::Value {
    serde_json::json!({
        "v": 1,
        "receiver": {"kind": "web", "build": "probe-1", "ua": "Mozilla/5.0 CrKey/1.56"},
        "caps": {"wt": true, "mse": true, "vdec": "absent", "vdec_hw": false, "adec": "absent",
                 "rtc": true, "rtc_h264": ["42e01f"], "rtc_opus": true, "rvfc": true,
                 "frames": "rvfc", "srt": null},
        "need": {"subtitles": false, "audio": null},
        "skip": {},
        "failed": null,
        "clock": {"t0": 1_794_705_012_000_000_i64}
    })
}

async fn ladder(
    rig: &Rig,
    token: &str,
    body: &serde_json::Value,
) -> (StatusCode, serde_json::Value, axum::http::HeaderMap) {
    let r = send(&rig.router, ladder_req(token, body)).await;
    let (status, headers) = (r.status(), r.headers().clone());
    let bytes = body_bytes(r).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or_default(),
        headers,
    )
}

async fn stream_doc(rig: &Rig, id: &str, token: &str) -> (StatusCode, serde_json::Value) {
    let r = send(
        &rig.router,
        support::get(&format!("/api/v1/cast/streams/{id}"), token),
    )
    .await;
    let status = r.status();
    (
        status,
        serde_json::from_slice(&body_bytes(r).await).unwrap_or_default(),
    )
}

/// The answer offers `hls` only, with the clock pair, `no-store` and the
/// report route's CORS; the probe and the playing rung reach the owner's
/// stream document.
#[tokio::test]
async fn the_ladder_offers_hls_with_the_clock_and_stores_the_probe() {
    let rig = rig();
    *rig.cast.clock.lock().unwrap() = Some(CastClock {
        epoch_generation: 7,
        media_us: 5_400_000_000,
        wall_unix_us: 1_794_705_000_000_000,
    });
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (token, id) = (token_of(&doc), doc["id"].as_str().unwrap().to_owned());
    let (status, answer, headers) = ladder(&rig, &token, &probe_body()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://cast.conspect.studio"
    );
    assert_eq!(headers[header::VARY], "Origin");
    assert_eq!(answer["v"], 1);
    assert_eq!(answer["attach"], serde_json::json!({"rung": "hls"}));
    assert_eq!(answer["then"], serde_json::json!([]));
    assert!(answer["srt"].is_null());
    let clock = &answer["clock"];
    assert_eq!(clock["source"], "epoch");
    assert_eq!(clock["epoch_generation"], 7);
    assert_eq!(clock["media_us"], 5_400_000_000_i64);
    assert_eq!(clock["wall_unix_us"], 1_794_705_000_000_000_i64);
    assert_eq!(clock["t0_unix_us"], 1_794_705_012_000_000.0);
    let (t1, t2) = (
        clock["t1_unix_us"].as_i64().unwrap(),
        clock["t2_unix_us"].as_i64().unwrap(),
    );
    assert!(
        t1 > 1_700_000_000_000_000 && t2 >= t1,
        "t1 {t1} t2 {t2}: engine wall clock, t2 after t1"
    );

    let (status, view) = stream_doc(&rig, &id, OPERATOR_TOKEN).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["receiver"]["kind"], "web");
    assert_eq!(view["receiver"]["caps"]["mse"], true);
    assert_eq!(view["receiver"]["caps"]["frames"], "rvfc");
    assert_eq!(
        view["receiver"]["caps"]["rtc_h264"],
        serde_json::json!(["42e01f"])
    );
    assert_eq!(view["transport"]["rung"], "hls");
    assert!(view["transport"]["since_unix_ms"].as_u64().is_some());
    assert_eq!(view["transport"]["fallbacks"], serde_json::json!([]));
    assert!(view["transport"]["latency_ms"].is_null());

    // A preflight of the ladder allows POST, as the report's.
    let preflight = send(
        &rig.router,
        public("OPTIONS", &format!("/cast/{token}/ladder"))
            .header(header::ORIGIN, "https://cast.conspect.studio")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
        "POST, OPTIONS"
    );
    assert_eq!(preflight.headers()[header::CACHE_CONTROL], "no-store");
}

/// The clock-only call answers the clock only; without a validated epoch
/// `clock` is `null` (never invented).
#[tokio::test]
async fn the_clock_only_call_and_no_epoch() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    let (status, answer, _) = ladder(&rig, &token, &probe_body()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(answer["clock"].is_null(), "no epoch: {answer}");
    assert_eq!(answer["attach"]["rung"], "hls");
    *rig.cast.clock.lock().unwrap() = Some(CastClock {
        epoch_generation: 1,
        media_us: 10,
        wall_unix_us: 20,
    });
    let (status, answer, _) = ladder(
        &rig,
        &token,
        &serde_json::json!({"v": 1, "clock": {"t0": 5}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let keys: Vec<&String> = answer.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["clock", "v"], "clock only: {answer}");
    assert_eq!(answer["clock"]["media_us"], 10);
}

/// Wrong types answer 400; unknown fields are ignored; more than 2 KiB is
/// 413; the rate is 1/s with a burst of 4, charged before validation.
#[tokio::test]
async fn ladder_validation_size_and_rate() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    let mut unknown = probe_body();
    unknown["future_field"] = serde_json::json!({"nested": [1, 2, 3]});
    unknown["caps"]["webgpu"] = serde_json::json!(true);
    assert_eq!(
        ladder(&rig, &token, &unknown).await.0,
        StatusCode::OK,
        "unknown fields ignored"
    );
    for bad in [
        serde_json::json!({"v": 1, "caps": {"wt": "yes"}}),
        serde_json::json!({"v": 1, "caps": {"rtc_h264": ["a","b","c","d","e","f","g","h","i"]}}),
        serde_json::json!({"v": 1, "receiver": {"ua": "u".repeat(201)}}),
    ] {
        assert_eq!(
            ladder(&rig, &token, &bad).await.0,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    // The burst of 4 is spent (1 good + 3 bad): the 5th call is refused
    // before its body is read, whatever the body.
    let r = send(&rig.router, ladder_req(&token, &probe_body())).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.headers()[header::RETRY_AFTER], "1");
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
    rig.advance(Duration::from_secs(1));
    for bad in [b"[1]".to_vec(), b"{\"v\":2}".to_vec(), b"not json".to_vec()] {
        rig.advance(Duration::from_secs(1));
        assert_eq!(
            send(&rig.router, ladder_raw(&token, bad)).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    rig.advance(Duration::from_secs(1));
    let mut big = probe_body();
    big["pad"] = serde_json::json!("x".repeat(2100));
    assert_eq!(
        ladder(&rig, &token, &big).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    rig.advance(Duration::from_secs(1));
    let mut fits = probe_body();
    let len = serde_json::to_vec(&fits).unwrap().len();
    fits["pad"] = serde_json::json!("x".repeat(2048 - len - 9));
    assert_eq!(serde_json::to_vec(&fits).unwrap().len(), 2048);
    assert_eq!(
        ladder(&rig, &token, &fits).await.0,
        StatusCode::OK,
        "exactly 2 KiB is taken"
    );
}

/// An unknown, revoked, expired or not-armed token, and an unknown file
/// under a live token, answer the same 404 as the media route.
#[tokio::test]
async fn the_ladder_of_a_dead_token_is_the_same_404() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (token, id) = (token_of(&doc), doc["id"].as_str().unwrap().to_owned());
    let (_, unknown_file) = fetch(&rig, &format!("/cast/{token}/nope-0.m4s")).await;
    for t in ["C".repeat(43), "short".to_owned()] {
        let r = send(&rig.router, ladder_req(&t, &probe_body())).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(body_bytes(r).await, unknown_file);
    }
    let r = send(
        &rig.router,
        delete(&format!("/api/v1/cast/streams/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = send(&rig.router, ladder_req(&token, &probe_body())).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND, "revoked");
    assert_eq!(body_bytes(r).await, unknown_file);
    // Expired: a never-fetched token lives 90 s.
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let token = token_of(&doc);
    rig.advance(Duration::from_secs(91));
    assert_eq!(
        ladder(&rig, &token, &probe_body()).await.0,
        StatusCode::NOT_FOUND,
        "expired"
    );
}

/// A ladder call never keeps a token alive on HLS (no push attachment: the
/// playlist fetch is the liveness), and does once a push attachment exists
/// (ADR-0114 decision 5.5; no rung attaches in this build, so the hook is
/// driven directly).
#[tokio::test]
async fn ladder_liveness_only_with_a_push_attachment() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (token, id) = (token_of(&doc), doc["id"].as_str().unwrap().to_owned());
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    // HLS only: ladder calls at 19, 38 and 57 s, then 3 s more: expired 60 s
    // after the last playlist fetch, whatever the ladder calls.
    for _ in 0..3 {
        rig.advance(Duration::from_secs(19));
        assert_eq!(
            ladder(
                &rig,
                &token,
                &serde_json::json!({"v": 1, "clock": {"t0": 1}})
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    rig.advance(Duration::from_secs(3));
    assert_eq!(
        ladder(&rig, &token, &probe_body()).await.0,
        StatusCode::NOT_FOUND,
        "no push attachment: the ladder is not liveness"
    );

    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (token, id2) = (token_of(&doc), doc["id"].as_str().unwrap().to_owned());
    assert_ne!(id, id2);
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::OK
    );
    assert!(rig.state.cast_streams.attach_push(&id2));
    for _ in 0..5 {
        rig.advance(Duration::from_secs(40));
        assert_eq!(
            ladder(
                &rig,
                &token,
                &serde_json::json!({"v": 1, "clock": {"t0": 1}})
            )
            .await
            .0,
            StatusCode::OK,
            "a push attachment: each ladder call counts as the playlist fetch"
        );
    }
    // A report counts the same.
    rig.advance(Duration::from_secs(40));
    let r = send(
        &rig.router,
        report_req(&token, b"{\"state\":\"playing\"}".to_vec()),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    rig.advance(Duration::from_secs(40));
    assert_eq!(ladder(&rig, &token, &probe_body()).await.0, StatusCode::OK);
    rig.state.cast_streams.detach_push(&id2);
    rig.advance(Duration::from_secs(61));
    assert_eq!(
        ladder(&rig, &token, &probe_body()).await.0,
        StatusCode::NOT_FOUND,
        "detached: expiry as before"
    );
}

/// The probe, the transport and the fallbacks are shown to the owner and to
/// admins only: another principal gets the same 404 as for an unknown id.
#[tokio::test]
async fn bola_the_probe_is_shown_to_the_owner_and_admins_only() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (token, id) = (token_of(&doc), doc["id"].as_str().unwrap().to_owned());
    assert_eq!(ladder(&rig, &token, &probe_body()).await.0, StatusCode::OK);
    let (status, owner) = stream_doc(&rig, &id, OPERATOR_TOKEN).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(owner["receiver"]["kind"], "web");
    let (status, admin) = stream_doc(&rig, &id, ADMIN_TOKEN).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(admin["transport"]["rung"], "hls");
    assert!(admin.get("path").is_none(), "the token only for the owner");
    let (_, missing) = stream_doc(&rig, "cast-stream-nope", OPERATOR_2).await;
    for other in [OPERATOR_2, VIEWER_TOKEN, SCOPED] {
        let (status, body) = stream_doc(&rig, &id, other).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{other}");
        assert!(body.get("receiver").is_none() && body.get("transport").is_none());
        assert_eq!(body["status"], missing["status"]);
    }
    // The list never shows another principal's stream either.
    let list = body_json(
        send(
            &rig.router,
            support::get("/api/v1/cast/streams", OPERATOR_2),
        )
        .await,
    )
    .await;
    assert!(list
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s["id"] != id.as_str()));
}

/// The stored probe and the fallbacks are bounded: a later probe replaces
/// the earlier (one per stream), at most 8 fallbacks are kept (oldest
/// forgotten), and the stream's report carries the latency figures.
#[tokio::test]
async fn the_stored_probe_and_fallbacks_are_bounded() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (token, id) = (token_of(&doc), doc["id"].as_str().unwrap().to_owned());
    for i in 0..20_u64 {
        rig.advance(Duration::from_secs(1));
        let mut body = probe_body();
        body["receiver"]["build"] = serde_json::json!(format!("b{i}"));
        body["failed"] = serde_json::json!({"rung": "moq", "stage": "first-frame", "ms": i});
        assert_eq!(ladder(&rig, &token, &body).await.0, StatusCode::OK);
    }
    let (_, view) = stream_doc(&rig, &id, OPERATOR_TOKEN).await;
    assert_eq!(
        view["receiver"]["build"], "b19",
        "the last probe replaces the earlier"
    );
    let fallbacks = view["transport"]["fallbacks"].as_array().unwrap();
    assert_eq!(fallbacks.len(), 8);
    assert_eq!(fallbacks[0]["ms"], 12, "oldest forgotten first");
    assert_eq!(fallbacks[7]["stage"], "first-frame");
    let report = serde_json::json!({"v": 1, "state": "playing", "transport": {
        "rung": "hls", "first_frame_ms": 640, "latency_method": "frame",
        "latency_ms": {"median": 7200, "p95": 7900, "samples": 148, "clock_error_ms": 2},
        "resets": {"soft": 0, "hard": 0, "last": null}, "stalled": false}});
    let r = send(
        &rig.router,
        report_req(&token, serde_json::to_vec(&report).unwrap()),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let (_, view) = stream_doc(&rig, &id, OPERATOR_TOKEN).await;
    let t = &view["transport"];
    assert_eq!(t["first_frame_ms"], 640);
    assert_eq!(
        t["latency_ms"],
        serde_json::json!({"median": 7200, "p95": 7900, "samples": 148, "method": "frame", "clock_error_ms": 2})
    );
    assert_eq!(t["resets"]["soft"], 0);
    assert_eq!(t["stalled"], false);
    assert_eq!(
        t["rung"], "hls",
        "the rung stays the one the engine offered"
    );
    // `unavailable` never shows a figure.
    rig.advance(Duration::from_secs(1));
    let report = serde_json::json!({"v": 1, "transport": {"latency_method": "unavailable",
        "latency_ms": {"median": 1, "p95": 1, "samples": 1}, "stalled": true}});
    send(
        &rig.router,
        report_req(&token, serde_json::to_vec(&report).unwrap()),
    )
    .await;
    let (_, view) = stream_doc(&rig, &id, OPERATOR_TOKEN).await;
    assert!(view["transport"]["latency_ms"].is_null());
    assert_eq!(view["transport"]["latency_method"], "unavailable");
    assert_eq!(view["transport"]["stalled"], true);
}

/// The ladder runs the same token check as the media route: a take to a
/// feed the owner may not read revokes the token, and its ladder call then
/// answers 404 (the ABUSE-1 barrier is part of the one admission function).
#[tokio::test]
async fn the_ladder_runs_the_shared_token_check() {
    let rig = rig();
    let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of(&doc);
    assert_eq!(ladder(&rig, &token, &probe_body()).await.0, StatusCode::OK);
    // The engine falls back to a source the scoped owner may not read; the
    // readback shows it before any outcome is relayed.
    rig.routing
        .live
        .lock()
        .unwrap()
        .outputs
        .get_mut("cast-1")
        .unwrap()
        .bus = "source:secret-cam".to_owned();
    rig.advance(Duration::from_secs(1));
    assert_eq!(
        ladder(&rig, &token, &probe_body()).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fetch(&rig, &format!("/cast/{token}/master.m3u8")).await.0,
        StatusCode::NOT_FOUND
    );
}

/// A POST to `/cast/<token>/<file>` whose body is held until `release`.
fn held_public_post(
    path: &str,
    body: Vec<u8>,
    polled: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
) -> Request<Body> {
    let stream = async_stream::stream! {
        let _ = polled.send(());
        let _ = release.await;
        yield Ok::<_, std::io::Error>(body);
    };
    public("POST", path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from_stream(stream))
        .unwrap()
}

/// ADR-0114 5.1, the request in flight: a report or ladder call whose body is
/// still arriving when the token is revoked, or when the engine falls back
/// to a feed its owner may not read, answers the generic 404 whatever the
/// body (valid, malformed, oversized), and stores nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_in_flight_across_a_revoke_or_fallback_is_the_generic_404() {
    let mut big = probe_body();
    big["pad"] = serde_json::json!("x".repeat(2100));
    let bodies: Vec<(&str, Vec<u8>)> = vec![
        ("report", serde_json::to_vec(&serde_json::json!({"v": 1, "state": "playing", "transport": {"first_frame_ms": 1, "latency_method": "unavailable"}})).unwrap()),
        ("ladder", serde_json::to_vec(&probe_body()).unwrap()),
        ("ladder", b"[not json".to_vec()),
        ("ladder", serde_json::to_vec(&big).unwrap()),
        ("report", b"[not json".to_vec()),
        ("report", big.to_string().into_bytes()),
    ];
    for (revoke, (file, body)) in [true, false]
        .into_iter()
        .flat_map(|r| bodies.clone().into_iter().map(move |b| (r, b)))
    {
        let rig = rig();
        let (status, doc) = create(&rig, SCOPED, serde_json::json!({"output": "output-0"})).await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        let (token, id) = (token_of(&doc), doc["id"].as_str().unwrap().to_owned());
        let (_, unknown_file) = fetch(&rig, &format!("/cast/{token}/nope-0.m4s")).await;
        let (polled_tx, polled_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let request = held_public_post(
            &format!("/cast/{token}/{file}"),
            body,
            polled_tx,
            release_rx,
        );
        let router = rig.router.clone();
        let call = tokio::spawn(async move { send(&router, request).await });
        polled_rx.await.unwrap();
        if revoke {
            let r = send(
                &rig.router,
                delete(&format!("/api/v1/cast/streams/{id}"), SCOPED),
            )
            .await;
            assert_eq!(r.status(), StatusCode::NO_CONTENT);
        } else {
            rig.routing
                .live
                .lock()
                .unwrap()
                .outputs
                .get_mut("cast-1")
                .unwrap()
                .bus = "source:secret-cam".to_owned();
        }
        release_tx.send(()).unwrap();
        let response = call.await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{file} revoke={revoke}"
        );
        assert_eq!(
            body_bytes(response).await,
            unknown_file,
            "{file} revoke={revoke}: the generic body"
        );
        assert_eq!(rig.state.cast_streams.servable_on("cast-1"), 0);
    }
}

/// The preflight of a token route runs the shared check too: a dead token
/// gets the generic 404, a live one the 204 with the methods.
#[tokio::test]
async fn the_preflight_runs_the_shared_token_check() {
    let rig = rig();
    let (_, doc) = create(&rig, OPERATOR_TOKEN, serde_json::json!({})).await;
    let (token, id) = (token_of(&doc), doc["id"].as_str().unwrap().to_owned());
    let preflight = |t: String, file: &'static str| {
        public("OPTIONS", &format!("/cast/{t}/{file}"))
            .header(header::ORIGIN, "https://cast.conspect.studio")
            .body(Body::empty())
            .unwrap()
    };
    for file in ["ladder", "report", "master.m3u8"] {
        assert_eq!(
            send(&rig.router, preflight(token.clone(), file))
                .await
                .status(),
            StatusCode::NO_CONTENT,
            "{file}"
        );
        let r = send(&rig.router, preflight("C".repeat(43), file)).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{file}");
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://cast.conspect.studio"
        );
    }
    send(
        &rig.router,
        delete(&format!("/api/v1/cast/streams/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(
        send(&rig.router, preflight(token, "ladder")).await.status(),
        StatusCode::NOT_FOUND,
        "revoked"
    );
}

// ---------------------------------------------------------------- ADR-0114 slice 4: the MoQ rung

mod moq_rung {
    use super::*;
    use multiview_control::auth::Principal;
    use multiview_control::cast_streams::identity::{identity, CastAttachment, Component};
    use multiview_control::moq::{
        MoqFence, MoqLease, MoqProvider, MoqRegistry, MoqReject, MoqVideo,
    };
    use multiview_control::WhepScope;
    use std::time::Duration;

    #[derive(Default)]
    struct Fake {
        /// `(principal key id, scope label)` of each cast admission.
        admitted: Mutex<Vec<(String, String)>>,
        attachments: Mutex<Vec<Arc<CastAttachment>>>,
        revoked: Arc<AtomicU64>,
    }
    struct Revoke(Arc<AtomicU64>);
    impl MoqFence for Revoke {
        fn revoke(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl MoqProvider for Fake {
        fn available(&self) -> bool {
            true
        }
        fn admit(
            &self,
            _: &Principal,
            _: &WhepScope,
            _: &str,
            _: Duration,
        ) -> Result<(MoqLease, Arc<dyn MoqFence>), MoqReject> {
            Err(MoqReject::Unavailable)
        }
        fn admit_cast(
            &self,
            principal: &Principal,
            scope: &WhepScope,
            _: &str,
            _: Duration,
            gate: Arc<CastAttachment>,
        ) -> Result<(MoqLease, Arc<dyn MoqFence>), MoqReject> {
            self.admitted
                .lock()
                .unwrap()
                .push((principal.key_id.clone(), scope.label()));
            self.attachments.lock().unwrap().push(gate);
            Ok((
                MoqLease {
                    lease_id: String::new(),
                    generation: 1,
                    expires_at: String::new(),
                    expires_in_ms: 0,
                    url: "https://engine.test/moq?ticket=t".into(),
                    broadcast: "media".into(),
                    protocol: "moq-transport-18".into(),
                    video: MoqVideo {
                        codec: "avc1.640029".into(),
                        coded_width: 640,
                        coded_height: 360,
                        description: None,
                    },
                    video_alternatives: vec![],
                    audio: vec![],
                    clock_wall_micros: None,
                },
                Arc::new(Revoke(Arc::clone(&self.revoked))),
            ))
        }
    }

    fn moq_rig(capacity: usize) -> (Rig, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        let provider: Arc<dyn MoqProvider> = fake.clone();
        let rig = rig_with(move |state| {
            state
                .with_moq(Arc::new(MoqRegistry::new(
                    provider,
                    Duration::from_secs(30),
                    capacity,
                )))
                .with_cast_ladder(vec!["moq".into(), "hls".into()])
        });
        (rig, fake)
    }

    /// A stream of SCOPED (owner of output-0, may read source `a`) on
    /// output-0 showing `a`: `(id, token)`.
    async fn scoped_stream(rig: &Rig) -> (String, String) {
        let (status, doc) = create(
            rig,
            SCOPED,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        (doc["id"].as_str().unwrap().to_owned(), token_of(&doc))
    }

    /// The ladder attaches `MoQ` through the shared check: one admission with
    /// the owner's principal on the cast output only, the lease fields of
    /// decision 3, `then: ["hls"]`, and the attachment cleared for the
    /// identities current now and registered with the token.
    #[tokio::test]
    async fn the_ladder_attaches_moq_cleared_for_the_present() {
        let (rig, fake) = moq_rig(16);
        let (id, token) = scoped_stream(&rig).await;
        let (status, body, headers) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(body["attach"]["rung"], "moq", "{body}");
        assert_eq!(body["attach"]["broadcast"], "media");
        assert_eq!(body["attach"]["url"], "https://engine.test/moq?ticket=t");
        assert_eq!(body["attach"]["video"]["codec"], "avc1.640029");
        assert!(body["attach"]["expires_in_ms"].as_u64().unwrap() <= 30_000);
        assert_eq!(body["then"], serde_json::json!(["hls"]));
        let admitted = fake.admitted.lock().unwrap().clone();
        assert_eq!(
            admitted,
            [("cs-scoped".to_owned(), "output:cast-1".to_owned())]
        );
        let attachment = fake.attachments.lock().unwrap()[0].clone();
        assert!(attachment
            .clearance()
            .clears(&Component::Video, identity(&Component::Video, "program")));
        assert_eq!(rig.state.cast_streams.attachments(&id).len(), 1);
    }

    /// Review note R2-N4: no subscription left gives the next rung, not an
    /// error; a receiver without a frame counter is never offered `MoQ`.
    #[tokio::test]
    async fn no_subscription_left_offers_the_next_rung() {
        let (rig, fake) = moq_rig(0);
        let (_, token) = scoped_stream(&rig).await;
        let (status, body, _) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["attach"], serde_json::json!({"rung": "hls"}));
        let (rig, fake2) = moq_rig(16);
        let (_, token) = scoped_stream(&rig).await;
        let mut no_frames = probe_body();
        no_frames["caps"]["frames"] = serde_json::Value::Null;
        let (_, body, _) = ladder(&rig, &token, &no_frames).await;
        assert_eq!(body["attach"]["rung"], "hls");
        assert!(fake.admitted.lock().unwrap().is_empty());
        assert!(fake2.admitted.lock().unwrap().is_empty());
    }

    /// Decision 5.2: deleting the stream fences the attachment and closes
    /// the lease (the transport fence runs); the token then gets the 404.
    #[tokio::test]
    async fn a_revoke_fences_the_moq_attachment_and_closes_its_lease() {
        let (rig, fake) = moq_rig(16);
        let (id, token) = scoped_stream(&rig).await;
        let (_, body, _) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(body["attach"]["rung"], "moq");
        let attachment = fake.attachments.lock().unwrap()[0].clone();
        let r = send(
            &rig.router,
            delete(&format!("/api/v1/cast/streams/{id}"), SCOPED),
        )
        .await;
        assert!(r.status().is_success(), "{}", r.status());
        assert!(attachment.is_fenced());
        assert!(
            fake.revoked.load(Ordering::SeqCst) >= 1,
            "the lease's transport fence ran"
        );
        let (status, _, _) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// Decision 5.4 "Who mints": a take the owner may read clears the live
    /// attachment for the new identity before the engine hears of it and
    /// registers that identity as requested; a take the owner may not read
    /// revokes the token and fences the attachment before the take is sent.
    #[tokio::test]
    async fn a_take_clears_or_fences_the_live_attachment() {
        let (rig, fake) = moq_rig(16);
        let (_, token) = scoped_stream(&rig).await;
        let (_, body, _) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(body["attach"]["rung"], "moq", "{body}");
        let attachment = fake.attachments.lock().unwrap()[0].clone();
        let readable = send(
            &rig.router,
            route_take(
                OPERATOR_TOKEN,
                "moq-take-a",
                "output-0",
                serde_json::json!({"bus": "program"}),
            ),
        )
        .await;
        assert_eq!(readable.status(), StatusCode::ACCEPTED);
        let program = identity(&Component::Video, "program");
        assert!(attachment.clearance().clears(&Component::Video, program));
        let labels = rig.cast.labels["cast-1"].clone();
        assert_eq!(
            labels.label(
                program,
                &mut multiview_control::cast_streams::identity::Consumed::default()
            ),
            program,
            "registered as requested"
        );
        assert!(!attachment.is_fenced());
        let takes_before = rig.routing.takes().len();
        let unreadable = send(
            &rig.router,
            route_take(
                OPERATOR_TOKEN,
                "moq-take-secret",
                "output-0",
                serde_json::json!({"source": "secret-cam"}),
            ),
        )
        .await;
        assert_eq!(unreadable.status(), StatusCode::ACCEPTED);
        assert!(attachment.is_fenced(), "revoked and fenced");
        assert_eq!(rig.routing.takes().len(), takes_before + 1);
        assert!(!attachment.clearance().clears(
            &Component::Video,
            identity(&Component::Video, "src:secret-cam")
        ));
    }

    /// Decision 3: a call reporting `failed` for `MoQ` answers with the next
    /// rung (here HLS), not `MoQ` again.
    #[tokio::test]
    async fn a_failed_moq_answers_the_next_rung() {
        let (rig, fake) = moq_rig(16);
        let (_, token) = scoped_stream(&rig).await;
        let mut failed = probe_body();
        failed["failed"] = serde_json::json!({"rung": "moq", "stage": "first-frame", "ms": 3000});
        let (status, body, _) = ladder(&rig, &token, &failed).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["attach"]["rung"], "hls", "{body}");
        assert!(fake.admitted.lock().unwrap().is_empty());
    }

    /// Lens 2 (PR 516): an engine fallback the control plane has not seen
    /// yet is labelled in the engine range; a new attachment is never
    /// cleared for it. The ladder then offers HLS, where every request runs
    /// the barrier.
    #[tokio::test]
    async fn an_engine_minted_label_is_never_cleared_for_a_new_attachment() {
        use multiview_control::cast_streams::identity::engine_minted;
        let (rig, fake) = moq_rig(16);
        let (_, token) = scoped_stream(&rig).await;
        rig.cast.labels["cast-1"].record(
            &Component::Audio,
            5,
            engine_minted(identity(&Component::Audio, "src:secret-cam")),
        );
        let (status, body, _) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["attach"], serde_json::json!({"rung": "hls"}), "{body}");
        assert!(fake.admitted.lock().unwrap().is_empty());
    }
}

// ---------------------------------------------------------------- ADR-0114 slice 5: the WebRTC rung

mod webrtc_rung {
    use super::*;
    use multiview_control::cast_streams::identity::{
        engine_minted, identity, CastAttachment, Component,
    };
    use multiview_control::cast_webrtc::{CastWebRtc, CastWhepAnswer, CastWhepReject};

    #[derive(Default)]
    struct Fake {
        offers: Mutex<Vec<(String, String)>>,
        attachments: Mutex<Vec<Arc<CastAttachment>>>,
        released: AtomicU64,
        refuse: std::sync::atomic::AtomicBool,
    }
    impl CastWebRtc for Fake {
        fn available(&self, _: &str) -> bool {
            true
        }
        fn negotiate(
            &self,
            config_id: &str,
            offer: &str,
            attachment: Arc<CastAttachment>,
        ) -> Result<CastWhepAnswer, CastWhepReject> {
            if self.refuse.load(Ordering::SeqCst) {
                return Err(CastWhepReject::Unavailable);
            }
            self.offers
                .lock()
                .unwrap()
                .push((config_id.to_owned(), offer.to_owned()));
            self.attachments.lock().unwrap().push(attachment);
            Ok(CastWhepAnswer {
                session_id: "sess-1".into(),
                sdp: "v=0\r\nanswer".into(),
            })
        }
        fn release(&self, _: &str, _: &str) -> bool {
            self.released.fetch_add(1, Ordering::SeqCst);
            true
        }
    }

    fn rtc_rig() -> (Rig, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        let rung: multiview_control::cast_webrtc::SharedCastWebRtc = fake.clone();
        let rig = rig_with(move |state| {
            state
                .with_cast_webrtc(rung)
                .with_cast_ladder(vec!["webrtc".into(), "hls".into()])
        });
        (rig, fake)
    }

    async fn scoped(rig: &Rig) -> (String, String) {
        let (status, doc) = create(
            rig,
            SCOPED,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        (doc["id"].as_str().unwrap().to_owned(), token_of(&doc))
    }

    fn offer(token: &str, body: Vec<u8>) -> Request<Body> {
        public("POST", &format!("/cast/{token}/whep"))
            .header(header::CONTENT_TYPE, "application/sdp")
            .body(Body::from(body))
            .unwrap()
    }

    /// Decision 3: the ladder names WebRTC (the receiver then posts its
    /// offer); the offer is answered `201 application/sdp`, `no-store`, the
    /// attachment cleared for the present and registered with the token.
    #[tokio::test]
    async fn the_ladder_names_webrtc_and_the_offer_is_answered() {
        let (rig, fake) = rtc_rig();
        let (id, token) = scoped(&rig).await;
        let (status, body, _) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["attach"],
            serde_json::json!({"rung": "webrtc", "whep": "whep"})
        );
        assert_eq!(body["then"], serde_json::json!(["hls"]));
        let r = send(&rig.router, offer(&token, b"v=0\r\noffer".to_vec())).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        assert_eq!(r.headers()[header::CONTENT_TYPE], "application/sdp");
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(body_bytes(r).await, b"v=0\r\nanswer");
        assert_eq!(fake.offers.lock().unwrap()[0].0, "cast-1");
        let attachment = fake.attachments.lock().unwrap()[0].clone();
        assert_eq!(attachment.rung, "webrtc");
        assert!(attachment
            .clearance()
            .clears(&Component::Video, identity(&Component::Video, "program")));
        assert_eq!(rig.state.cast_streams.attachments(&id).len(), 1);
    }

    /// Bounds and the shared check: 64 KiB offer cap (413), a dead token is
    /// the same 404, the per-token rate applies.
    #[tokio::test]
    async fn offer_bounds_dead_tokens_and_rate() {
        let (rig, _) = rtc_rig();
        let (id, token) = scoped(&rig).await;
        let r = send(&rig.router, offer(&token, vec![b'a'; 64 * 1024 + 1])).await;
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let mut statuses = Vec::new();
        for _ in 0..6 {
            statuses.push(
                send(&rig.router, offer(&token, b"v=0".to_vec()))
                    .await
                    .status(),
            );
        }
        assert!(
            statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
            "{statuses:?}"
        );
        rig.state.cast_streams.revoke(&id, "test").unwrap();
        let r = send(&rig.router, offer(&token, b"v=0".to_vec())).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_bytes(r).await, b"not found\n");
    }

    /// Decision 5.2: DELETE fences the attachment (its closer ends the
    /// session); a revoke does too.
    #[tokio::test]
    async fn delete_and_revoke_fence_the_webrtc_attachment() {
        let (rig, fake) = rtc_rig();
        let (id, token) = scoped(&rig).await;
        let r = send(&rig.router, offer(&token, b"v=0".to_vec())).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let first = fake.attachments.lock().unwrap()[0].clone();
        let r = send(
            &rig.router,
            public("DELETE", &format!("/cast/{token}/whep"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert!(first.is_fenced());
        rig.now.fetch_add(2000, Ordering::SeqCst);
        let r = send(&rig.router, offer(&token, b"v=0".to_vec())).await;
        assert_eq!(r.status(), StatusCode::CREATED);
        let second = fake.attachments.lock().unwrap()[1].clone();
        rig.state.cast_streams.revoke(&id, "test").unwrap();
        assert!(second.is_fenced());
    }

    /// Decision 5.4 / lens 2 of PR 516: no WebRTC attachment is cleared for
    /// an engine-minted label; the engine refusing is `503`, not an error
    /// that names the feed.
    #[tokio::test]
    async fn engine_minted_labels_and_refusals_are_503() {
        let (rig, fake) = rtc_rig();
        let (_, token) = scoped(&rig).await;
        rig.cast.labels["cast-1"].record(
            &Component::Video,
            5,
            engine_minted(identity(&Component::Video, "src:secret-cam")),
        );
        let r = send(&rig.router, offer(&token, b"v=0".to_vec())).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(fake.offers.lock().unwrap().is_empty());
        let (rig, fake) = rtc_rig();
        let (_, token) = scoped(&rig).await;
        fake.refuse.store(true, Ordering::SeqCst);
        let r = send(&rig.router, offer(&token, b"v=0".to_vec())).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// The rung is off unless `[cast] ladder` enables it (the kill switch of
    /// "Cast media status").
    #[tokio::test]
    async fn the_ladder_kill_switch_turns_webrtc_off() {
        let fake = Arc::new(Fake::default());
        let rung: multiview_control::cast_webrtc::SharedCastWebRtc = fake.clone();
        let rig = rig_with(move |state| state.with_cast_webrtc(rung));
        let (_, token) = scoped(&rig).await;
        let (_, body, _) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(body["attach"]["rung"], "hls");
        let r = send(&rig.router, offer(&token, b"v=0".to_vec())).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(fake.offers.lock().unwrap().is_empty());
    }
}

// ---------------------------------------------------------------- ADR-0114 slice 6: the SRT rung

mod srt_rung {
    use super::*;
    use multiview_control::cast_srt::{CastSrt, Registrar, SrtOffer};
    use multiview_control::cast_streams::identity::{
        engine_minted, identity, CastAttachment, Component,
    };

    type Issued = (String, String, Arc<CastAttachment>, Registrar);

    #[derive(Default)]
    struct Fake {
        issued: Mutex<Vec<Issued>>,
        refuse: std::sync::atomic::AtomicBool,
        host: Mutex<Option<String>>,
    }
    impl CastSrt for Fake {
        fn available(&self, _: &str) -> bool {
            true
        }
        fn issue(
            &self,
            config_id: &str,
            token: &str,
            attachment: Arc<CastAttachment>,
            register: Registrar,
        ) -> Option<SrtOffer> {
            if self.refuse.load(Ordering::SeqCst) {
                return None;
            }
            self.issued.lock().unwrap().push((
                config_id.to_owned(),
                token.to_owned(),
                attachment,
                register,
            ));
            Some(SrtOffer {
                tracks: vec![
                    multiview_control::cast_srt::SrtTrack {
                        name: "Program".into(),
                        language: Some("eng".into()),
                    },
                    multiview_control::cast_srt::SrtTrack {
                        name: "NewsOne".into(),
                        language: None,
                    },
                ],
                host: self.host.lock().unwrap().clone(),
                port: 9010,
                latency_ms: 250,
                sid: "AAAAAAAAAAAAAAAAAAAAAA".into(),
                expires_in_ms: 30_000,
            })
        }
    }

    fn srt_rig() -> (Rig, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        let rung: multiview_control::cast_srt::SharedCastSrt = fake.clone();
        let rig = rig_with(move |state| {
            state
                .with_cast_srt(rung)
                .with_cast_ladder(vec!["srt".into(), "hls".into()])
        });
        (rig, fake)
    }

    async fn scoped(rig: &Rig) -> (String, String) {
        let (status, doc) = create(
            rig,
            SCOPED,
            serde_json::json!({"output": "output-0", "feed": {"source": "a"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        (doc["id"].as_str().unwrap().to_owned(), token_of(&doc))
    }

    fn android() -> serde_json::Value {
        let mut body = probe_body();
        body["receiver"] =
            serde_json::json!({"kind": "android-tv", "build": "t", "ua": "Conspect-AndroidTV/1"});
        body["caps"] = serde_json::json!({"srt": "1.5.7", "frames": null});
        body
    }

    async fn ladder_host(
        rig: &Rig,
        token: &str,
        body: &serde_json::Value,
        host: &str,
    ) -> serde_json::Value {
        let req = public("POST", &format!("/cast/{token}/ladder"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::HOST, host)
            .body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap();
        let r = send(&rig.router, req).await;
        assert_eq!(r.status(), StatusCode::OK);
        serde_json::from_slice(&body_bytes(r).await).unwrap()
    }

    /// The rung is offered to an Android TV app and only to it, with the
    /// request's host when none is configured; nothing is registered with the
    /// token until the listener authenticated a connection.
    #[tokio::test]
    async fn offered_only_to_the_android_app_and_registered_only_after_auth() {
        let (rig, fake) = srt_rig();
        let (id, token) = scoped(&rig).await;
        // A web receiver (and a probe-less call) gets HLS.
        let (_, body, _) = ladder(&rig, &token, &probe_body()).await;
        assert_eq!(body["attach"]["rung"], "hls");
        assert!(fake.issued.lock().unwrap().is_empty());
        // Android claim with libsrt too old: HLS.
        let mut old = android();
        old["caps"]["srt"] = serde_json::json!("1.5.6");
        rig.now.fetch_add(2000, Ordering::SeqCst);
        assert_eq!(
            ladder_host(&rig, &token, &old, "cast.example.net:443").await["attach"]["rung"],
            "hls"
        );
        rig.now.fetch_add(2000, Ordering::SeqCst);
        let body = ladder_host(&rig, &token, &android(), "cast.example.net:443").await;
        assert_eq!(
            body["attach"],
            serde_json::json!({"rung": "srt", "host": "cast.example.net", "port": 9010,
                "audio": [{"name": "Program", "language": "eng"}, {"name": "NewsOne", "language": null}],
                "latency_ms": 250, "sid": "AAAAAAAAAAAAAAAAAAAAAA", "expires_in_ms": 30000})
        );
        assert_eq!(body["then"], serde_json::json!(["hls"]));
        assert!(
            rig.state.cast_streams.attachments(&id).is_empty(),
            "nothing registered at issue"
        );
        // The configured host wins; an IPv6 literal Host is unbracketed.
        *fake.host.lock().unwrap() = Some("srt.example.net".into());
        rig.now.fetch_add(2000, Ordering::SeqCst);
        assert_eq!(
            ladder_host(&rig, &token, &android(), "x").await["attach"]["host"],
            "srt.example.net"
        );
        *fake.host.lock().unwrap() = None;
        rig.now.fetch_add(2000, Ordering::SeqCst);
        assert_eq!(
            ladder_host(&rig, &token, &android(), "[2001:db8::1]:8443").await["attach"]["host"],
            "2001:db8::1"
        );
        // A malformed Host: no SRT offer (and the unusable attachment is fenced).
        rig.now.fetch_add(2000, Ordering::SeqCst);
        assert_eq!(
            ladder_host(&rig, &token, &android(), "a b").await["attach"]["rung"],
            "hls"
        );
        let issued = fake.issued.lock().unwrap();
        assert!(issued.last().unwrap().2.is_fenced());
        // The registrar of the offer that was served registers after auth.
        let (_, tok, attachment, register) = &issued[issued.len() - 2];
        assert_eq!(tok, &token);
        assert_eq!(attachment.rung, "srt");
        assert!(attachment
            .clearance()
            .clears(&Component::Video, identity(&Component::Video, "program")));
        assert!(register(attachment));
        assert_eq!(rig.state.cast_streams.attachments(&id).len(), 1);
    }

    /// Reviewer finding D3 / lens 2: a connection authenticated after the
    /// token was revoked, or after the content changed to an engine-minted
    /// label, is never registered.
    #[tokio::test]
    async fn the_registrar_refuses_a_revoked_token_and_an_engine_minted_change() {
        let (rig, fake) = srt_rig();
        let (id, token) = scoped(&rig).await;
        ladder_host(&rig, &token, &android(), "h.example").await;
        let (_, _, attachment, register) = fake.issued.lock().unwrap()[0].clone();
        rig.cast.labels["cast-1"].record(
            &Component::Video,
            5,
            engine_minted(identity(&Component::Video, "src:secret-cam")),
        );
        assert!(!register(&attachment), "changed labels are never attached");
        rig.cast.labels["cast-1"].record(
            &Component::Video,
            6,
            identity(&Component::Video, "program"),
        );
        let (rig, fake) = srt_rig();
        let (id2, token2) = scoped(&rig).await;
        ladder_host(&rig, &token2, &android(), "h.example").await;
        let (_, _, attachment, register) = fake.issued.lock().unwrap()[0].clone();
        rig.state.cast_streams.revoke(&id2, "test").unwrap();
        assert!(!register(&attachment), "a revoked token is never attached");
        let _ = id;
    }

    /// No room / no listener: the offer falls through to HLS, never an error.
    #[tokio::test]
    async fn a_refusing_listener_falls_through_to_hls() {
        let (rig, fake) = srt_rig();
        let (_, token) = scoped(&rig).await;
        fake.refuse.store(true, Ordering::SeqCst);
        let body = ladder_host(&rig, &token, &android(), "h.example").await;
        assert_eq!(body["attach"]["rung"], "hls");
    }

    /// `[cast] ladder` without `srt` never offers it.
    #[tokio::test]
    async fn the_ladder_kill_switch_turns_srt_off() {
        let fake = Arc::new(Fake::default());
        let rung: multiview_control::cast_srt::SharedCastSrt = fake.clone();
        let rig = rig_with(move |state| state.with_cast_srt(rung));
        let (_, token) = scoped(&rig).await;
        let body = ladder_host(&rig, &token, &android(), "h.example").await;
        assert_eq!(body["attach"]["rung"], "hls");
        assert!(fake.issued.lock().unwrap().is_empty());
    }

    /// `GET /api/v1/cast/config` carries `android_tv` (default false).
    #[tokio::test]
    async fn config_reports_android_tv() {
        let rig = rig_with(|state| state.with_cast_android_tv(true));
        let r = send(
            &rig.router,
            support::get("/api/v1/cast/config", OPERATOR_TOKEN),
        )
        .await;
        let doc: serde_json::Value = serde_json::from_slice(&body_bytes(r).await).unwrap();
        assert_eq!(doc["android_tv"], true);
        let rig = super::rig();
        let r = send(
            &rig.router,
            support::get("/api/v1/cast/config", OPERATOR_TOKEN),
        )
        .await;
        let doc: serde_json::Value = serde_json::from_slice(&body_bytes(r).await).unwrap();
        assert_eq!(doc["android_tv"], false);
    }
}
