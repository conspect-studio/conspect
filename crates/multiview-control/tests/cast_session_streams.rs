//! ADR-0111 C2: a server-side Cast session (ADR-M011) plays a cast stream
//! when the engine runs a cast output: it launches the configured receiver
//! app, LOADs the absolute `https` token URL (fMP4, LIVE), owns its stream
//! (stop revokes it, a revoked stream ends the session), publishes the
//! player state, and never exposes the token (answer, list, audit, events,
//! logs). Driven through the real router with a fake cast engine, a fake
//! routing seam and a scripted CASTV2 channel (socket-free).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::needless_pass_by_value
)]

mod support;

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use multiview_config::{MultiviewConfig, StartMode};
use multiview_control::auth::{ApiKeyStore, Principal, Role};
use multiview_control::cast_engine::{CastEngine, CastEngineError, CastOutputStatus};
use multiview_control::devices::cast::media::{CastDelivery, CastMediaBase};
use multiview_control::devices::cast::protocol::{
    CastAppId, CastFrame, NS_MEDIA, NS_RECEIVER, PLATFORM_RECEIVER_ID, SENDER_ID,
};
use multiview_control::devices::cast::runtime::CastSessionFactory;
use multiview_control::devices::cast::session::{
    CastSessionConfig, ScriptedChannel, ScriptedConnector, ScriptedInbound, SentFrames,
};
use multiview_control::devices::cast::store::redact_cast_url;
use multiview_control::devices::DevicePollerRegistry;
use multiview_control::output_routing::{
    AudioPlanCost, OutputLive, OutputOutcome, OutputRouting, OutputTakeRequest, PlanCost,
    PlanRefusal, RoutedAudio, RoutedFeed, RoutingLive, TakeSubmitError,
};
use multiview_control::{
    boot_model::BootModel, command_bus, AppState, EngineStateSnapshot, InMemoryRepository,
};
use multiview_engine::EnginePublisher;
use multiview_events::Event;
use support::{body_json, send, OPERATOR_TOKEN, VIEWER_TOKEN};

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
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "a"
[[outputs]]
kind = "cast"
id = "cast-1"
codec = "h264"
"##;

/// Operator confined to output-0 and source `a`, without the Program scope.
const NO_PROGRAM: &str = "cs-np.cs-np-secret";
const BASE: &str = "https://engine.example.org";
const APP: &str = "8E05190C";

fn keys() -> ApiKeyStore {
    let mut keys = support::seeded_keys();
    keys.register(
        "full-only",
        "test-full-only",
        Principal {
            key_id: "full-only".to_owned(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: Some(vec!["output-0".to_owned(), "program:main".to_owned()]),
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "cs-np",
        "cs-np-secret",
        Principal {
            key_id: "cs-np".to_owned(),
            role: Role::Operator,
            scoped_object_ids: Some(vec!["output-0".to_owned(), "a".to_owned()]),
            scoped_output_ids: Some(vec!["output-0".to_owned()]),
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "stranger",
        "stranger-secret",
        Principal {
            key_id: "stranger".to_owned(),
            role: Role::Operator,
            scoped_object_ids: Some(vec![
                "output-0".to_owned(),
                "a".to_owned(),
                "me1".to_owned(),
            ]),
            scoped_output_ids: Some(vec!["output-0".to_owned(), "program:main".to_owned()]),
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "site-b",
        "site-b-secret",
        Principal {
            key_id: "site-b".to_owned(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: Some(vec!["site-b".to_owned()]),
        },
    );
    keys
}

/// One or two independently activated cast outputs over real directories.
struct FakeCast {
    dir: PathBuf,
    active: Mutex<std::collections::BTreeSet<String>>,
    profiles: bool,
}

impl CastEngine for FakeCast {
    fn outputs(&self) -> Vec<CastOutputStatus> {
        let active_ids = self.active.lock().unwrap();
        let active = active_ids.contains("cast-1");
        let mut outputs = vec![CastOutputStatus {
            id: "cast-1".to_owned(),
            dir: self.dir.clone(),
            active,
            ready: active,
            generation: 1,
            video_segments: if active { 9 } else { 0 },
            dropped_packets: 0,
            last_error: None,
            disabled: false,
            width: 640,
            height: 360,
            fps_num: 25,
            fps_den: 1,
        }];
        if self.profiles {
            outputs[0].width = 1920;
            outputs[0].height = 1080;
            let active = active_ids.contains("small");
            outputs.push(CastOutputStatus {
                id: "small".into(),
                active,
                ready: active,
                video_segments: if active { 9 } else { 0 },
                width: 1280,
                height: 720,
                dir: self.dir.with_file_name("small"),
                ..outputs[0].clone()
            });
        }
        outputs
    }
    fn activate(&self, id: &str, _preroll: bool) -> Result<u64, CastEngineError> {
        self.active.lock().unwrap().insert(id.to_owned());
        Ok(1)
    }
    fn deactivate(&self, id: &str) -> Result<(), CastEngineError> {
        self.active.lock().unwrap().remove(id);
        Ok(())
    }
}

/// A routing seam whose cast output shows Program; takes apply at once.
struct FakeRouting {
    live: Mutex<RoutingLive>,
    /// Outputs whose take needs an encoder that is not free (the plan).
    no_encoder: Mutex<Vec<String>>,
    /// What the plan refuses, and for which output.
    plan_refusal: Mutex<Option<(String, PlanRefusal)>>,
    /// Run inside each take, before its outcome.
    on_take: Mutex<Option<TakeHook>>,
    /// Outputs whose takes the engine refuses, and with which outcome.
    refuse: Mutex<Vec<(String, String)>>,
    /// The outputs of the cast takes to a source or layout, in order.
    takes: Mutex<Vec<String>>,
    tx: SyncSender<OutputOutcome>,
    rx: Mutex<Option<Receiver<OutputOutcome>>>,
}

type TakeHook = Box<dyn Fn(&FakeRouting, &str) + Send + Sync>;

impl FakeRouting {
    /// What `output` shows.
    fn show(&self, output: &str, bus: &str) {
        let mut live = self.live.lock().unwrap();
        bus.clone_into(&mut live.outputs.get_mut(output).unwrap().bus);
    }
}

impl OutputRouting for FakeRouting {
    fn plan(&self, output: &str, _feed: &RoutedFeed) -> Result<PlanCost, PlanRefusal> {
        if let Some((refused, why)) = self.plan_refusal.lock().unwrap().as_ref() {
            if refused == output {
                return Err(*why);
            }
        }
        let full = self.no_encoder.lock().unwrap().iter().any(|o| o == output);
        Ok(PlanCost {
            needs_encoder: full,
            sessions_in_use: 0,
            sessions_max: None,
            encoder_full: full,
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
        let bus = take.video.as_ref().unwrap().bus_name();
        if bus != "program" {
            self.takes.lock().unwrap().push(take.output.clone());
        }
        if let Some(hook) = self.on_take.lock().unwrap().as_ref() {
            hook(self, &take.output);
        }
        let refused = {
            let refuse = self.refuse.lock().unwrap();
            let found = refuse.iter().find(|(output, _)| *output == take.output);
            found.map(|(_, outcome)| outcome.clone())
        };
        if refused.is_none() {
            self.live
                .lock()
                .unwrap()
                .outputs
                .get_mut(&take.output)
                .unwrap()
                .bus = bus;
        }
        let _ = self.tx.send(OutputOutcome {
            operation_id: take.operation_id,
            output: take.output,
            tick: 1,
            outcome: refused.unwrap_or_else(|| "applied".to_owned()),
            feed: take.video,
            audio: None,
        });
        Ok(())
    }
    fn snapshot(&self) -> Option<RoutingLive> {
        Some(self.live.lock().unwrap().clone())
    }
    fn subscribe_outcomes(&self) -> Option<Receiver<OutputOutcome>> {
        self.rx.lock().unwrap().take()
    }
}

fn routing() -> Arc<FakeRouting> {
    let (tx, rx) = std::sync::mpsc::sync_channel(16);
    let mut live = RoutingLive::default();
    live.outputs.insert(
        "cast-1".to_owned(),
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
    Arc::new(FakeRouting {
        live: Mutex::new(live),
        no_encoder: Mutex::default(),
        plan_refusal: Mutex::default(),
        on_take: Mutex::default(),
        refuse: Mutex::default(),
        takes: Mutex::default(),
        tx,
        rx: Mutex::new(Some(rx)),
    })
}

fn from_device(namespace: &str, payload: serde_json::Value) -> CastFrame {
    CastFrame {
        namespace: namespace.to_owned(),
        source: PLATFORM_RECEIVER_ID.to_owned(),
        destination: SENDER_ID.to_owned(),
        payload: payload.to_string(),
    }
}

/// A device that runs `app_id` once launched, then reports `player_state`.
fn device_script(
    app_id: &str,
    player_state: &str,
    idle_reason: Option<&str>,
) -> Vec<ScriptedInbound> {
    let mut entry = serde_json::json!({ "mediaSessionId": 1, "playerState": player_state });
    if let Some(reason) = idle_reason {
        entry["idleReason"] = serde_json::Value::from(reason);
    }
    vec![
        ScriptedInbound::Frame(from_device(
            NS_RECEIVER,
            serde_json::json!({
                "type": "RECEIVER_STATUS",
                "requestId": 1,
                "status": { "applications": [{
                    "appId": app_id,
                    "sessionId": "s-1",
                    "transportId": "t-1",
                    "displayName": "Receiver"
                }] }
            }),
        )),
        ScriptedInbound::Frame(from_device(
            NS_MEDIA,
            serde_json::json!({ "type": "MEDIA_STATUS", "requestId": 0, "status": [entry] }),
        )),
        ScriptedInbound::Hang,
    ]
}

struct Rig {
    router: axum::Router,
    routing: Arc<FakeRouting>,
    state: AppState,
    sent: SentFrames,
    /// Milliseconds the stream clock is ahead of the wall clock.
    ahead: Arc<std::sync::atomic::AtomicU64>,
    _dir: tempfile::TempDir,
}

/// The rig: one cast output, the given `cast_media_base` (`None` = unset),
/// the registered receiver app id, and a device that runs `device_app`.
fn rig_with(base: Option<&str>, app_id: Option<&str>, device_app: &str, state_token: &str) -> Rig {
    make_rig(base, app_id, device_app, state_token, false)
}

fn make_rig(
    base: Option<&str>,
    app_id: Option<&str>,
    device_app: &str,
    state_token: &str,
    profiles: bool,
) -> Rig {
    let browser = multiview_control::devices::discovery::NullBrowser;
    make_browsing_rig(
        base,
        app_id,
        device_app,
        state_token,
        profiles,
        Arc::new(browser),
    )
}

fn make_browsing_rig(
    base: Option<&str>,
    app_id: Option<&str>,
    device_app: &str,
    state_token: &str,
    profiles: bool,
    browser: Arc<dyn multiview_control::devices::discovery::DiscoveryBrowser>,
) -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("cast-1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("master.m3u8"), "#EXTM3U\n").unwrap();
    let mut doc = DOC.to_owned();
    if profiles {
        doc = doc
            .replace("width = 640", "width = 1920")
            .replace("height = 360", "height = 1080");
        doc.push_str("\n[[outputs]]\nkind = \"cast\"\nid = \"small\"\nformat = { width = 1280, height = 720 }\n");
        std::fs::create_dir_all(tmp.path().join("small")).unwrap();
    }
    let config = MultiviewConfig::load_from_toml(&doc).unwrap();
    config.validate().unwrap();
    let seeded = multiview_control::seed_resources(&config).unwrap();
    let engine = Arc::new(EnginePublisher::<EngineStateSnapshot, Event>::new(256));
    let (sender, _receiver) = command_bus(64);
    let (channel, sent) =
        ScriptedChannel::new(device_script(device_app, state_token, Some("ERROR")));
    let factory = CastSessionFactory::new(
        Arc::new(ScriptedConnector::new(vec![channel])),
        Arc::new(CastDelivery::new()),
        CastSessionConfig::test_fast(),
    );
    let ahead = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let routing = routing();
    let mut state = AppState::new(
        Arc::clone(&engine),
        sender,
        Arc::new(InMemoryRepository::new()),
        Arc::new(keys()),
    )
    .with_seeded_resources(seeded)
    .with_base_document(serde_json::to_value(&config).unwrap())
    .with_boot_model(Arc::new(BootModel::new(
        tmp.path().join("multiview.toml"),
        config.clone(),
        config,
        StartMode::Boot,
        false,
        None,
    )))
    .with_output_routing({
        let seam = Arc::clone(&routing);
        if profiles {
            let mut live = seam.live.lock().unwrap();
            let program = live.outputs["cast-1"].clone();
            live.outputs.insert("small".into(), program);
        }
        seam
    })
    .with_cast_engine(Arc::new(FakeCast {
        dir,
        profiles,
        active: Mutex::default(),
    }))
    .with_cast_streams(Arc::new({
        let ahead = Arc::clone(&ahead);
        multiview_control::cast_streams::CastStreams::with_clock(Arc::new(move || {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            u64::try_from(now.as_millis()).unwrap()
                + ahead.load(std::sync::atomic::Ordering::SeqCst)
        }))
    }))
    .with_discovery_browser(browser)
    .with_cast_app_id(app_id.map(str::to_owned))
    .with_device_pollers(Arc::new(DevicePollerRegistry::with_factory(Arc::new(
        factory,
    ))));
    if let Some(base) = base {
        let base = CastMediaBase::parse(base).unwrap();
        state = state.with_cast_delivery(Arc::new(CastDelivery::new().with_base(base)));
    }
    Rig {
        router: multiview_control::router(state.clone()),
        routing,
        state,
        sent,
        ahead,
        _dir: tmp,
    }
}

fn rig() -> Rig {
    rig_with(Some(BASE), Some(APP), APP, "PLAYING")
}

#[tokio::test]
async fn compatible_rendition_uses_visible_endpoint_model_not_friendly_name() {
    use multiview_control::devices::discovery::{DiscoveredService, RawDiscoveredService};
    for (model, address, expected) in [
        ("Google Nest Hub", "[2001:db8::20]:8009", "output-1"),
        ("Google Nest Hub Max", "192.0.2.20:8009", "output-1"),
        ("Google Nest Hub Max", "192.0.2.20", "output-1"),
        ("Google Nest Hub", "[2001:db8::20]", "output-1"),
        ("Google Nest Hub", "[2001:db8::20]:8010", "output-0"),
        ("Google Nest Hub", "[2001:db8::21]:8009", "output-0"),
        ("Chromecast Ultra", "[2001:db8::20]:8009", "output-0"),
    ] {
        let rig = make_rig(Some(BASE), Some(APP), APP, "PLAYING", true);
        let raw = RawDiscoveredService::new(
            "_googlecast._tcp.local.",
            "device",
            "device.local.",
            8009,
            vec![
                "2001:db8::20".parse().unwrap(),
                "192.0.2.20".parse().unwrap(),
            ],
            vec![("md".into(), model.into())],
        );
        rig.state.discovery.upsert(DiscoveredService::from_raw(
            &raw,
            None,
            std::time::Instant::now() + Duration::from_secs(60),
            None,
        ));
        let mut body = start_body(None);
        body["address"] = address.into();
        body["name"] = "Google Nest Hub".into();
        let (status, doc) = start(&rig, OPERATOR_TOKEN, body).await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        assert_eq!(doc["output"], expected, "{model} {address}");
    }
}

#[tokio::test]
async fn only_fresh_visible_discovery_can_limit_automatic_output_choice() {
    use multiview_control::devices::discovery::{DiscoveredService, RawDiscoveredService};
    for (domain, expired, pin, expected) in [
        (Some("site-a"), false, false, "output-1"),
        (Some("site-b"), false, false, "output-0"),
        (None, false, false, "output-0"),
        (Some("site-a"), true, false, "output-0"),
        (Some("site-a"), false, true, "output-0"),
    ] {
        let rig = make_rig(Some(BASE), Some(APP), APP, "PLAYING", true);
        let raw = RawDiscoveredService::new(
            "_googlecast._tcp.local.",
            "hub",
            "hub.local.",
            8009,
            vec!["2001:db8::20".parse().unwrap()],
            vec![("md".into(), "Google Nest Hub".into())],
        );
        let ttl = if expired {
            Duration::ZERO
        } else {
            Duration::from_secs(60)
        };
        rig.state.discovery.upsert(DiscoveredService::from_raw(
            &raw,
            None,
            std::time::Instant::now() + ttl,
            domain.map(str::to_owned),
        ));
        let mut body = start_body(Some(serde_json::json!({"bus":"program"})));
        if pin {
            body["output"] = "output-0".into();
        }
        let (status, doc) = start(&rig, support::DISCOVERY_SCOPED_TOKEN, body).await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        assert_eq!(doc["output"], expected);
    }
}

fn start_body(feed: Option<serde_json::Value>) -> serde_json::Value {
    let mut body = serde_json::json!({ "address": "[2001:db8::20]:8009", "name": "Lounge TV" });
    if let Some(feed) = feed {
        body["feed"] = feed;
    }
    body
}

async fn start(rig: &Rig, token: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    let response = send(
        &rig.router,
        support::post_json("/api/v1/cast/sessions", token, &body),
    )
    .await;
    let status = response.status();
    (status, body_json(response).await)
}

fn delete(path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

/// The frames the actor sent so far, as JSON payloads.
fn sent_payloads(sent: &SentFrames) -> Vec<(String, serde_json::Value)> {
    sent.lock()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f.namespace.clone(),
                serde_json::from_str(&f.payload).unwrap(),
            )
        })
        .collect()
}

/// Wait (bounded) until the actor sent a frame of `kind`.
async fn wait_for_frame(sent: &SentFrames, kind: &str) -> serde_json::Value {
    for _ in 0..200 {
        if let Some((_, body)) = sent_payloads(sent)
            .into_iter()
            .find(|(_, b)| b["type"] == kind)
        {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the actor never sent {kind}");
}

/// The single stream's token, read through the registry as the owner would.
fn token_of_only_stream(state: &AppState) -> String {
    let streams = state.cast_streams.list();
    assert_eq!(streams.len(), 1, "exactly one stream");
    state.cast_streams.get(&streams[0].id).unwrap().1
}

#[tokio::test]
async fn a_session_launches_the_configured_receiver_and_loads_the_absolute_token_url() {
    let rig = rig();
    let (status, doc) = start(
        &rig,
        OPERATOR_TOKEN,
        start_body(Some(serde_json::json!({"source": "a"}))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let token = token_of_only_stream(&rig.state);
    let launch = wait_for_frame(&rig.sent, "LAUNCH").await;
    assert_eq!(launch["appId"], APP, "the registered receiver is launched");
    let load = wait_for_frame(&rig.sent, "LOAD").await;
    let media = &load["media"];
    let url = format!("{BASE}/cast/{token}/master.m3u8");
    assert_eq!(media["contentId"], url.as_str());
    assert_eq!(media["contentUrl"], url.as_str());
    assert_eq!(media["contentType"], "application/vnd.apple.mpegurl");
    assert_eq!(media["streamType"], "LIVE");
    assert_eq!(media["hlsSegmentFormat"], "fmp4");
    assert_eq!(media["hlsVideoSegmentFormat"], "fmp4");
    assert_eq!(media["customData"]["title"], "Lounge TV");
    // The answer carries the redacted URL and the owned stream.
    assert_eq!(
        doc["media_url"],
        format!("{BASE}/cast/<redacted>/master.m3u8").as_str()
    );
    assert_eq!(doc["output"], "output-0");
    let stream_id = doc["stream_id"].as_str().unwrap().to_owned();
    assert_eq!(rig.state.cast_streams.list()[0].id, stream_id);
    assert_eq!(rig.state.cast_streams.list()[0].owner, "operator-key");
    // The player state the receiver reports is published.
    let id = doc["id"].as_str().unwrap().to_owned();
    let mut seen = serde_json::Value::Null;
    for _ in 0..200 {
        let r = send(
            &rig.router,
            support::get(&format!("/api/v1/cast/sessions/{id}"), VIEWER_TOKEN),
        )
        .await;
        seen = body_json(r).await;
        if seen["player_state"] == "playing" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(seen["player_state"], "playing", "{seen}");
    assert!(
        seen.get("idle_reason").is_none(),
        "no reason while playing: {seen}"
    );
}

#[tokio::test]
async fn without_a_registered_receiver_the_default_media_receiver_is_launched() {
    let rig = rig_with(Some(BASE), None, "CC1AD845", "BUFFERING");
    let (status, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let launch = wait_for_frame(&rig.sent, "LAUNCH").await;
    assert_eq!(launch["appId"], "CC1AD845");
    // The launched default receiver is recognised: the LOAD follows.
    let load = wait_for_frame(&rig.sent, "LOAD").await;
    assert_eq!(load["media"]["streamType"], "LIVE");
}

#[tokio::test]
async fn an_idle_receiver_publishes_its_reason() {
    let rig = rig_with(Some(BASE), Some(APP), APP, "IDLE");
    let (_, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    let mut seen = serde_json::Value::Null;
    for _ in 0..200 {
        let r = send(
            &rig.router,
            support::get(&format!("/api/v1/cast/sessions/{id}"), OPERATOR_TOKEN),
        )
        .await;
        seen = body_json(r).await;
        if seen["player_state"] == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(seen["player_state"], "idle", "{seen}");
    assert_eq!(seen["idle_reason"], "ERROR");
}

#[tokio::test]
async fn no_absolute_https_base_is_refused_before_any_stream_exists() {
    for base in [None, Some("http://[2001:db8::1]:8080")] {
        let rig = rig_with(base, Some(APP), APP, "PLAYING");
        let (status, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{doc}");
        assert!(
            doc["type"]
                .as_str()
                .unwrap()
                .ends_with("cast-no-public-base"),
            "{doc}"
        );
        assert!(doc["detail"].as_str().unwrap().contains("cast_media_base"));
        assert!(rig.state.cast_streams.list().is_empty(), "no stream minted");
        assert!(rig.state.cast_sessions.list().is_empty(), "no session");
        assert!(rig.sent.lock().unwrap().is_empty(), "nothing dialled");
    }
}

#[tokio::test]
async fn the_session_stream_uses_the_stream_routes_authorization() {
    let rig = rig();
    // A viewer cannot start a session at all.
    let (status, _) = start(&rig, VIEWER_TOKEN, start_body(None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Program (the default feed) needs the Program scope: refused like
    // POST /cast/streams refuses it, before any stream or dial.
    let (status, doc) = start(&rig, NO_PROGRAM, start_body(None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{doc}");
    let r = send(
        &rig.router,
        support::post_json("/api/v1/cast/streams", NO_PROGRAM, &serde_json::json!({})),
    )
    .await;
    let status = r.status();
    let direct = body_json(r).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{direct}");
    assert!(rig.state.cast_streams.list().is_empty());
    assert!(rig.sent.lock().unwrap().is_empty());
    // A source it may read is allowed.
    let (status, doc) = start(
        &rig,
        NO_PROGRAM,
        start_body(Some(serde_json::json!({"source": "a"}))),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    assert_eq!(rig.state.cast_streams.list()[0].owner, "cs-np");
}

#[tokio::test]
async fn stopping_the_session_revokes_its_stream() {
    let rig = rig();
    let (_, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
    let token = token_of_only_stream(&rig.state);
    let _ = wait_for_frame(&rig.sent, "LOAD").await;
    let id = doc["id"].as_str().unwrap();
    let r = send(
        &rig.router,
        delete(&format!("/api/v1/cast/sessions/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let stop = wait_for_frame(&rig.sent, "STOP").await;
    assert_eq!(stop["sessionId"], "s-1", "the receiver is told to stop");
    assert!(
        rig.state.cast_streams.list().is_empty(),
        "the stream is revoked"
    );
    let r = send(
        &rig.router,
        Request::builder()
            .uri(format!("/cast/{token}/master.m3u8"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "the token is dead at once"
    );
}

#[tokio::test]
async fn a_revoked_stream_ends_its_session_and_a_stream_session_cannot_be_saved() {
    let rig = rig();
    let (_, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    let stream = doc["stream_id"].as_str().unwrap().to_owned();
    let _ = wait_for_frame(&rig.sent, "LOAD").await;
    let r = send(
        &rig.router,
        support::post_json(
            &format!("/api/v1/cast/sessions/{id}/save"),
            OPERATOR_TOKEN,
            &serde_json::json!({"device_id": "tv-1"}),
        ),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::CONFLICT,
        "a temporary stream is not a device"
    );
    let r = send(
        &rig.router,
        delete(&format!("/api/v1/cast/streams/{stream}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = send(
        &rig.router,
        support::get(&format!("/api/v1/cast/sessions/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "the session ended with its stream"
    );
    let _ = wait_for_frame(&rig.sent, "STOP").await;
}

#[test]
fn redaction_keeps_origin_and_file_only() {
    assert_eq!(
        redact_cast_url("https://e.example.org/cast/AbC-_123/master.m3u8"),
        "https://e.example.org/cast/<redacted>/master.m3u8"
    );
    assert_eq!(
        redact_cast_url("http://192.0.2.7:8080/hls/out/a.m3u8"),
        "http://192.0.2.7:8080/hls/out/a.m3u8"
    );
    assert_eq!(CastAppId::parse("8e05190c").unwrap().as_str(), "8E05190C");
    assert!(CastAppId::parse("8E05190").is_none());
    assert!(CastAppId::parse("8E05190G").is_none());
    assert_eq!(CastAppId::default().as_str(), "CC1AD845");
}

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
fn the_session_token_never_reaches_an_answer_a_list_the_audit_an_event_or_a_log() {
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
        let rig = rig_with(Some(BASE), Some(APP), APP, "IDLE");
        let mut events = rig.state.engine.subscribe();
        let (status, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        let token = token_of_only_stream(&rig.state);
        let load = wait_for_frame(&rig.sent, "LOAD").await;
        assert!(
            load.to_string().contains(&token),
            "only the LOAD carries it"
        );
        let id = doc["id"].as_str().unwrap().to_owned();
        let mut answers = doc.to_string();
        for path in [
            "/api/v1/cast/sessions".to_owned(),
            format!("/api/v1/cast/sessions/{id}"),
        ] {
            let r = send(&rig.router, support::get(&path, OPERATOR_TOKEN)).await;
            answers.push_str(&body_json(r).await.to_string());
        }
        let r = send(
            &rig.router,
            delete(&format!("/api/v1/cast/sessions/{id}"), OPERATOR_TOKEN),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert!(!answers.contains(&token), "token in an answer");
        assert!(answers.contains("/cast/<redacted>/master.m3u8"));
        let audit = serde_json::to_string(&rig.state.audit.list(None).unwrap()).unwrap();
        assert!(!audit.contains(&token), "token in the audit log");
        assert!(
            audit.contains("<redacted>"),
            "the session start is audited redacted"
        );
        while let Ok(event) = events.try_recv() {
            assert!(
                !format!("{:?}", event.event).contains(&token),
                "token in an event"
            );
        }
        let logs = capture.0.lock().unwrap().clone();
        assert!(!logs.contains(&token), "token in a log line");
    });
}

#[tokio::test]
async fn unavailable_or_busy_hd_never_falls_through_to_full_resolution() {
    use multiview_control::devices::discovery::{DiscoveredService, RawDiscoveredService};
    let rig = make_rig(Some(BASE), Some(APP), APP, "PLAYING", true);
    let raw = RawDiscoveredService::new(
        "_googlecast._tcp.local.",
        "hub",
        "hub.local.",
        8009,
        vec!["2001:db8::20".parse().unwrap()],
        vec![("md".into(), "Google Nest Hub".into())],
    );
    rig.state.discovery.upsert(DiscoveredService::from_raw(
        &raw,
        None,
        std::time::Instant::now() + Duration::from_secs(60),
        None,
    ));
    // No authorized compatible profile. Never expose or activate the hidden output.
    let (status, doc) = start(&rig, "full-only.test-full-only", start_body(None)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/cast-unavailable");
    assert!(rig.state.cast_streams.list().is_empty());
    // A different feed already owns the HD output. Leave it alone.
    let occupied = send(
        &rig.router,
        support::post_json(
            "/api/v1/cast/streams",
            OPERATOR_TOKEN,
            &serde_json::json!({"output":"output-1", "feed":{"source":"a"}}),
        ),
    )
    .await;
    assert_eq!(occupied.status(), StatusCode::CREATED);
    let before = token_of_only_stream(&rig.state);
    let (status, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/cast-capacity");
    // The full-size output is free: say which size is missing.
    let detail = doc["detail"].as_str().unwrap();
    assert!(detail.contains("1280x720"), "{detail}");
    assert_eq!(token_of_only_stream(&rig.state), before);
    assert_eq!(rig.state.cast_sessions.list().len(), 0);
}

const HUB_AT: &str = "[2001:db8::20]:8009";
const TV_AT: &str = "[2001:db8::21]:8009";
const TV_2_AT: &str = "[2001:db8::22]:8009";

/// A rig with a 1920x1080 (`output-0`) and a 1280x720 (`output-1`) cast
/// output, and a discovered Nest Hub at [`HUB_AT`].
fn sized_rig() -> Rig {
    use multiview_control::devices::discovery::{DiscoveredService, RawDiscoveredService};
    let rig = make_rig(Some(BASE), Some(APP), APP, "PLAYING", true);
    let raw = RawDiscoveredService::new(
        "_googlecast._tcp.local.",
        "hub",
        "hub.local.",
        8009,
        vec!["2001:db8::20".parse().unwrap()],
        vec![("md".into(), "Google Nest Hub".into())],
    );
    rig.state.discovery.upsert(DiscoveredService::from_raw(
        &raw,
        None,
        std::time::Instant::now() + Duration::from_secs(60),
        None,
    ));
    rig
}

/// Cast `feed` to `address`: the output the session got.
async fn output_for(rig: &Rig, address: &str, feed: serde_json::Value) -> String {
    let mut body = start_body(Some(feed));
    body["address"] = address.into();
    let (status, doc) = start(rig, OPERATOR_TOKEN, body).await;
    assert_eq!(status, StatusCode::CREATED, "{address}: {doc}");
    doc["output"].as_str().unwrap().to_owned()
}

fn source_a() -> serde_json::Value {
    serde_json::json!({"source": "a"})
}

/// The output of every live session, by address.
fn session_outputs(rig: &Rig) -> std::collections::BTreeMap<String, String> {
    let sessions = rig.state.cast_sessions.list().into_iter();
    sessions.map(|s| (s.address, s.output)).collect()
}

/// A TV gets the free 1080p output although the same feed already plays on
/// the 720p output for a Nest Hub, whose session stays where it is. The next
/// TV shares the 1080p picture.
#[tokio::test]
async fn a_tv_gets_the_larger_output_while_a_hub_plays_the_same_feed() {
    let rig = sized_rig();
    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
    assert_eq!(output_for(&rig, TV_AT, source_a()).await, "output-0");
    assert_eq!(output_for(&rig, TV_2_AT, source_a()).await, "output-0");
    assert_eq!(*rig.routing.takes.lock().unwrap(), ["small", "cast-1"]);
    let outputs = session_outputs(&rig);
    assert_eq!(outputs[HUB_AT], "output-1", "not moved");
}

/// The other way round: the hub still gets the 720p output.
#[tokio::test]
async fn a_hub_gets_the_720p_output_while_a_tv_plays_the_same_feed() {
    let rig = sized_rig();
    assert_eq!(output_for(&rig, TV_AT, source_a()).await, "output-0");
    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
    assert_eq!(session_outputs(&rig)[TV_AT], "output-0", "not moved");
}

/// The larger output casts something else: the smaller one is shared, as
/// before.
#[tokio::test]
async fn a_tv_shares_the_smaller_output_when_the_larger_is_busy() {
    let rig = sized_rig();
    let program = serde_json::json!({"bus": "program"});
    assert_eq!(output_for(&rig, TV_2_AT, program).await, "output-0");
    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
    assert_eq!(output_for(&rig, TV_AT, source_a()).await, "output-1");
    assert_eq!(*rig.routing.takes.lock().unwrap(), ["small"]);
}

/// A larger output that cannot be used now (no free encoder in the plan or at
/// the open, or no picture in time) never refuses a cast that can share.
#[tokio::test]
async fn a_tv_shares_the_smaller_output_when_the_larger_is_refused() {
    for refusal in [
        "plan",
        "refused:capacity",
        "refused:feed-not-fresh",
        "refused:unroutable",
        "superseded",
    ] {
        let rig = sized_rig();
        rig.state.cast_streams.set_feed_wait(Duration::ZERO);
        assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
        if refusal == "plan" {
            rig.routing.no_encoder.lock().unwrap().push("cast-1".into());
        } else {
            let mut refuse = rig.routing.refuse.lock().unwrap();
            refuse.push(("cast-1".into(), refusal.into()));
        }
        assert_eq!(
            output_for(&rig, TV_AT, source_a()).await,
            "output-1",
            "{refusal}"
        );
        let on_large = rig.state.cast_streams.list().into_iter();
        assert_eq!(on_large.filter(|s| s.output == "output-0").count(), 0);
        let takes = rig.routing.takes.lock().unwrap().clone();
        let tried = if refusal == "plan" { 1 } else { 2 };
        assert_eq!(takes.len(), tried, "{refusal}: {takes:?}");
    }
}

/// Preview needs a switcher for a take, not for an output that shows it.
#[tokio::test]
async fn a_refusal_of_the_take_still_allows_sharing() {
    let rig = sized_rig();
    let preview = serde_json::json!({"bus": "preview"});
    assert_eq!(output_for(&rig, HUB_AT, preview.clone()).await, "output-1");
    *rig.routing.plan_refusal.lock().unwrap() =
        Some(("cast-1".to_owned(), PlanRefusal::SwitcherRequired));
    assert_eq!(output_for(&rig, TV_AT, preview).await, "output-1");
}

/// The next output is chosen from the state after the refusal: the hub ended
/// meanwhile, so its output is free to take.
#[tokio::test]
async fn an_output_that_became_free_during_a_refused_take_is_taken() {
    let rig = sized_rig();
    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
    let hub = rig.state.cast_streams.list()[0].id.clone();
    let refused = ("cast-1".to_owned(), "refused:capacity".to_owned());
    rig.routing.refuse.lock().unwrap().push(refused);
    let streams = Arc::clone(&rig.state.cast_streams);
    *rig.routing.on_take.lock().unwrap() = Some(Box::new(move |routing, output| {
        if output == "cast-1" {
            streams.remove(&hub);
            routing.show("small", "program");
        }
    }));
    assert_eq!(output_for(&rig, TV_AT, source_a()).await, "output-1");
    let takes = rig.routing.takes.lock().unwrap().clone();
    assert_eq!(takes, ["small", "cast-1", "small"]);
}

/// The other direction: an output that started to cast the feed meanwhile is
/// shared, never taken from under that cast.
#[tokio::test]
async fn an_output_that_casts_the_feed_by_now_is_shared() {
    let rig = sized_rig();
    let refused = ("cast-1".to_owned(), "refused:capacity".to_owned());
    rig.routing.refuse.lock().unwrap().push(refused);
    let streams = Arc::clone(&rig.state.cast_streams);
    *rig.routing.on_take.lock().unwrap() = Some(Box::new(move |routing, output| {
        if output == "cast-1" {
            let feed = RoutedFeed::Source("a".into());
            streams
                .claim("someone", "output-1", "small", &feed, true)
                .unwrap();
            routing.show("small", "src:a");
        }
    }));
    assert_eq!(output_for(&rig, TV_AT, source_a()).await, "output-1");
    assert_eq!(*rig.routing.takes.lock().unwrap(), ["cast-1"]);
}

/// Nobody shares: no encoder for the larger output leads to a take of the
/// smaller one, but a feed without a picture is not tried twice.
#[tokio::test]
async fn a_refused_larger_output_leads_to_the_smaller_free_one() {
    for (refusal, takes) in [
        ("refused:capacity", vec!["cast-1", "small"]),
        ("refused:feed-not-fresh", vec!["cast-1"]),
    ] {
        let rig = sized_rig();
        rig.state.cast_streams.set_feed_wait(Duration::ZERO);
        let refused = ("cast-1".to_owned(), refusal.to_owned());
        rig.routing.refuse.lock().unwrap().push(refused);
        let mut body = start_body(Some(source_a()));
        body["address"] = TV_AT.into();
        let (status, doc) = start(&rig, OPERATOR_TOKEN, body).await;
        if takes.len() == 2 {
            assert_eq!(status, StatusCode::CREATED, "{doc}");
            assert_eq!(doc["output"], "output-1");
        } else {
            assert_eq!(status, StatusCode::CONFLICT, "{doc}");
            assert_eq!(doc["type"], "/problems/refused-feed-not-fresh");
            assert!(rig.state.cast_streams.list().is_empty(), "a claim is left");
        }
        assert_eq!(*rig.routing.takes.lock().unwrap(), takes);
    }
}

/// The engine has probed source `a` as `width` x `height`.
fn probed(rig: &Rig, width: u32, height: u32) {
    probed_videos(rig, &[(width, height)]);
}

/// The engine has probed source `a` with these videos, in this order.
fn probed_videos(rig: &Rig, sizes: &[(u32, u32)]) {
    use multiview_core::stream::{
        StableStreamId, StreamDescriptor, StreamDetail, StreamInventory, StreamKind,
    };
    let video = |(pid, (width, height)): (u16, &(u32, u32))| {
        StreamDescriptor::new(
            StableStreamId::from_ts_pid(StreamKind::Video, pid),
            StreamKind::Video,
            "h264",
            StreamDetail::Video {
                width: *width,
                height: *height,
                frame_rate: None,
            },
        )
    };
    let streams = StreamInventory::from_streams((256..).zip(sizes).map(video).collect());
    rig.state.engine.state.publish(EngineStateSnapshot::from(
        serde_json::json!({ "inputs": { "a": { "streams": streams } } }),
    ));
}

/// The feed's own size decides, not the casts that play: no output larger
/// than the feed while one that is not larger can be used.
#[tokio::test]
async fn a_cast_is_not_enlarged_while_it_can_be_avoided() {
    for (width, height, expected) in [
        (1280, 720, "output-1"),
        // No output is as small: the smallest one above it.
        (720, 576, "output-1"),
        // Full height is not enlarged by the wider picture.
        (1440, 1080, "output-0"),
        (3840, 2160, "output-0"),
        // Not declared: taken as the canvas, never guessed low.
        (0, 0, "output-0"),
    ] {
        let rig = sized_rig();
        probed(&rig, width, height);
        let output = output_for(&rig, TV_AT, source_a()).await;
        assert_eq!(output, expected, "{width}x{height}");
    }
}

/// A size that is not known yet is never guessed low: not from a small second
/// video, and not from a canvas without a size.
#[tokio::test]
async fn an_unknown_size_gets_the_largest_output() {
    let rig = sized_rig();
    probed_videos(&rig, &[(0, 0), (320, 180)]);
    assert_eq!(output_for(&rig, TV_AT, source_a()).await, "output-0");
    let mut rig = sized_rig();
    let mut canvas = rig.state.running_canvas.clone().unwrap();
    (canvas.width, canvas.height) = (0, 0);
    let state = rig.state.clone().with_running_canvas(canvas);
    rig.router = multiview_control::router(state);
    let program = serde_json::json!({"bus": "program"});
    assert_eq!(output_for(&rig, TV_AT, program).await, "output-0");
}

/// The only output of the feed's size casts something else: the larger one is
/// used instead of a refusal.
#[tokio::test]
async fn a_small_feed_uses_the_larger_output_when_its_size_is_busy() {
    let rig = sized_rig();
    probed(&rig, 1280, 720);
    let program = serde_json::json!({"bus": "program"});
    assert_eq!(output_for(&rig, HUB_AT, program).await, "output-1");
    assert_eq!(output_for(&rig, TV_AT, source_a()).await, "output-0");
}

/// Known consequence of the rule: a TV on a 720p source holds the only 720p
/// output. A hub shares it for the same feed and is refused for another one.
#[tokio::test]
async fn a_tv_on_a_720p_source_holds_the_only_720p_output() {
    let rig = sized_rig();
    probed(&rig, 1280, 720);
    assert_eq!(output_for(&rig, TV_AT, source_a()).await, "output-1");
    let mut other = start_body(Some(serde_json::json!({"bus": "program"})));
    other["address"] = HUB_AT.into();
    let (status, doc) = start(&rig, OPERATOR_TOKEN, other).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/cast-capacity");
    let detail = doc["detail"].as_str().unwrap();
    assert!(detail.contains("1280x720"), "{detail}");
    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
    assert_eq!(*rig.routing.takes.lock().unwrap(), ["small"], "shared");
}

/// The same rule for a browser's stream.
#[tokio::test]
async fn a_browser_stream_gets_the_best_size() {
    let rig = sized_rig();
    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
    let stream = support::post_json(
        "/api/v1/cast/streams",
        OPERATOR_TOKEN,
        &serde_json::json!({ "feed": source_a() }),
    );
    let stream = body_json(send(&rig.router, stream).await).await;
    assert_eq!(stream["output"], "output-0", "{stream}");
}

/// The same rule when the engine itself brings a maintained display back,
/// while a hub plays the same feed on the 720p output.
#[tokio::test]
async fn a_display_that_reconnects_gets_the_best_size() {
    let rig = sized_rig();
    let mut body = start_body(Some(source_a()));
    body["address"] = TV_AT.into();
    body["maintain"] = true.into();
    let (status, doc) = start(&rig, OPERATOR_TOKEN, body).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let id = doc["id"].as_str().unwrap();
    let first = doc["stream_id"].as_str().unwrap().to_owned();
    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
    // Its stream is gone: the sweep drops the session, the reconcile loop
    // starts it again.
    assert!(rig.state.cast_streams.remove(&first).is_some());
    let again = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let session = rig.state.cast_sessions.get(id);
            if let Some(session) = session.filter(|s| s.stream_id.as_ref() != Some(&first)) {
                return session;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the display is started again");
    assert_eq!(again.output, "output-0");
}

/// One line says that a cast did not get the best size, and why.
#[test]
fn a_cast_at_another_size_is_logged_once() {
    let capture = Capture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    // See `a_refused_start_is_logged_once`: two subscribers, no cached "off".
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
        let program = serde_json::json!({"bus": "program"});
        for (case, reason) in [
            ("larger busy", Some("busy")),
            ("larger refused", Some("cast-no-encoder")),
            // The best output is used, although it enlarges: nothing to say.
            ("enlarged", None),
            ("enlarged, smaller busy", Some("busy")),
        ] {
            let rig = sized_rig();
            let (mut wanted, mut given) = ("wanted=1920x1080", "given=1280x720");
            let mut expected = "output-1";
            match case {
                "larger busy" => {
                    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
                    let other = output_for(&rig, TV_2_AT, program.clone()).await;
                    assert_eq!(other, "output-0");
                }
                "larger refused" => {
                    assert_eq!(output_for(&rig, HUB_AT, source_a()).await, "output-1");
                    rig.routing.no_encoder.lock().unwrap().push("cast-1".into());
                }
                "enlarged" => probed(&rig, 720, 576),
                _ => {
                    probed(&rig, 720, 576);
                    let other = output_for(&rig, HUB_AT, program.clone()).await;
                    assert_eq!(other, "output-1");
                    (wanted, given) = ("wanted=1280x720", "given=1920x1080");
                    expected = "output-0";
                }
            }
            assert_eq!(output_for(&rig, TV_AT, source_a()).await, expected);
            let logs = std::mem::take(&mut *capture.0.lock().unwrap());
            let lines: Vec<&str> = logs
                .lines()
                .filter(|l| l.contains("cast: not the best size"))
                .collect();
            // The displays before it got their best size: no line for them.
            assert_eq!(lines.len(), usize::from(reason.is_some()), "{case}: {logs}");
            let Some(reason) = reason else {
                continue;
            };
            for part in [wanted, given, reason, "src:a"] {
                assert!(lines[0].contains(part), "{case}, {part}: {}", lines[0]);
            }
        }
    });
}

/// A named output is used as it is, or refused: never another one.
#[tokio::test]
async fn a_named_output_wins_over_the_larger_one() {
    let rig = sized_rig();
    let mut body = start_body(Some(source_a()));
    body["address"] = TV_AT.into();
    body["output"] = "output-1".into();
    let (status, doc) = start(&rig, OPERATOR_TOKEN, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    assert_eq!(doc["output"], "output-1");
    rig.routing.no_encoder.lock().unwrap().push("cast-1".into());
    body["address"] = TV_2_AT.into();
    body["output"] = "output-0".into();
    let (status, doc) = start(&rig, OPERATOR_TOKEN, body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{doc}");
    assert_eq!(doc["type"], "/problems/cast-no-encoder");
}

#[tokio::test]
async fn three_displays_share_one_hd_slot_and_keep_independent_grants() {
    use multiview_control::devices::discovery::{DiscoveredService, RawDiscoveredService};
    let rig = make_rig(Some(BASE), Some(APP), APP, "PLAYING", true);
    let mut sessions = Vec::new();
    let mut grants = std::collections::BTreeSet::new();
    for i in 1..=3 {
        let ip = format!("2001:db8::{i}");
        let raw = RawDiscoveredService::new(
            "_googlecast._tcp.local.",
            format!("hub-{i}"),
            format!("hub-{i}.local."),
            8009,
            vec![ip.parse().unwrap()],
            vec![("md".into(), "Google Nest Hub".into())],
        );
        rig.state.discovery.upsert(DiscoveredService::from_raw(
            &raw,
            None,
            std::time::Instant::now() + Duration::from_secs(60),
            None,
        ));
        let mut body = start_body(None);
        body["address"] = format!("[{ip}]:8009").into();
        let (status, doc) = start(&rig, OPERATOR_TOKEN, body).await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        assert_eq!(doc["output"], "output-1");
        sessions.push(doc["id"].as_str().unwrap().to_owned());
        assert!(grants.insert(doc["stream_id"].as_str().unwrap().to_owned()));
        let slots = rig.state.cast_streams.slots();
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].config_id, "small");
        assert_eq!(slots[0].streams, i);
    }
    let path = format!("/api/v1/cast/sessions/{}", sessions[1]);
    assert_eq!(
        send(&rig.router, delete(&path, OPERATOR_TOKEN))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let slots = rig.state.cast_streams.slots();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].config_id, "small");
    assert_eq!(slots[0].streams, 2);
    let remaining = rig.state.cast_streams.list();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().all(|s| grants.contains(&s.id)));
}

#[tokio::test]
async fn two_receivers_share_one_picture_but_stop_independently() {
    let rig = rig();
    let body = start_body(Some(serde_json::json!({"bus":"program"})));
    let (status, first) = start(&rig, OPERATOR_TOKEN, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = start(&rig, OPERATOR_TOKEN, body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let mut other = body;
    other["address"] = serde_json::json!("[2001:db8::21]:8009");
    let (status, second) = start(&rig, OPERATOR_TOKEN, other).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_ne!(first["stream_id"], second["stream_id"]);
    for (doc, remaining) in [(&first, 1), (&second, 0)] {
        let path = format!("/api/v1/cast/sessions/{}", doc["id"].as_str().unwrap());
        assert_eq!(
            send(&rig.router, delete(&path, OPERATOR_TOKEN))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(rig.state.cast_sessions.list().len(), remaining);
        assert_eq!(rig.state.cast_streams.list().len(), remaining);
    }
}

#[tokio::test]
async fn handoff_requires_the_stream_owner_and_never_revokes_on_failure() {
    let rig = rig();
    let response = send(
        &rig.router,
        support::post_json(
            "/api/v1/cast/streams",
            OPERATOR_TOKEN,
            &serde_json::json!({"feed":{"bus":"program"}}),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let stream = body_json(response).await;
    let body =
        serde_json::json!({"address":"", "handoff_stream":stream["id"], "receiver_session":"s-1"});
    assert_eq!(
        start(&rig, NO_PROGRAM, body.clone()).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        start(&rig, OPERATOR_TOKEN, body).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(rig.state.cast_sessions.list().len(), 0);
    assert_eq!(rig.state.cast_streams.list().len(), 1);
    assert_eq!(sent_payloads(&rig.sent).len(), 0);
}

#[tokio::test]
async fn direct_report_handoff_keeps_the_existing_stream_until_engine_stop() {
    let mut rig = rig();
    let response = send(
        &rig.router,
        support::post_json(
            "/api/v1/cast/streams",
            OPERATOR_TOKEN,
            &serde_json::json!({"feed":{"bus":"program"}}),
        ),
    )
    .await;
    let stream = body_json(response).await;
    let path = stream["path"].as_str().unwrap();
    let report = Request::post(path.replace("master.m3u8", "report"))
        .extension(axum::extract::ConnectInfo(
            "[2001:db8::22]:40000"
                .parse::<std::net::SocketAddr>()
                .unwrap(),
        ))
        .header("x-forwarded-for", "192.0.2.4")
        .body(Body::from(r#"{"state":"playing"}"#))
        .unwrap();
    assert_eq!(
        send(&rig.router, report).await.status(),
        StatusCode::NO_CONTENT
    );
    let mut script = device_script(APP, "PLAYING", None);
    let mut status = from_device(
        NS_MEDIA,
        serde_json::json!({"type":"MEDIA_STATUS","requestId":2,"status":[{
            "mediaSessionId":17,"playerState":"PLAYING","media":{"contentId":format!("{BASE}{path}")}
        }]}),
    );
    status.source = "t-1".into();
    script[1] = ScriptedInbound::Frame(status);
    let (channel, sent) = ScriptedChannel::new(script);
    let factory = CastSessionFactory::new(
        Arc::new(ScriptedConnector::new(vec![channel])),
        Arc::new(CastDelivery::new()),
        CastSessionConfig::default(),
    );
    rig.state = rig
        .state
        .with_device_pollers(Arc::new(DevicePollerRegistry::with_factory(Arc::new(
            factory,
        ))));
    rig.router = multiview_control::router(rig.state.clone());
    let body =
        serde_json::json!({"address":"", "handoff_stream":stream["id"], "receiver_session":"s-1"});
    let (status, result) = start(&rig, OPERATOR_TOKEN, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{result}");
    let (again, retry) = start(&rig, OPERATOR_TOKEN, body).await;
    assert_eq!(again, StatusCode::CREATED);
    assert_eq!(result["id"], retry["id"]);
    assert_eq!(result["address"], "[2001:db8::22]:8009");
    assert_eq!(result["stream_id"], stream["id"]);
    assert_eq!(result["player_state"], "playing");
    assert!(!result.to_string().contains(path));
    assert_eq!(rig.state.cast_streams.list().len(), 1);
    assert!(sent_payloads(&sent)
        .iter()
        .all(|(_, v)| v["type"] == "CONNECT" || v["type"] == "GET_STATUS"));
    let stop = format!("/api/v1/cast/sessions/{}", result["id"].as_str().unwrap());
    assert_eq!(
        send(&rig.router, delete(&stop, OPERATOR_TOKEN))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(rig.state.cast_streams.list().is_empty());
    assert_eq!(wait_for_frame(&sent, "STOP").await["sessionId"], "s-1");
}

#[tokio::test]
async fn maintained_hd_ceiling_survives_restart_before_first_scan() {
    use multiview_control::devices::discovery::{DiscoveredService, RawDiscoveredService};
    let first = make_rig(Some(BASE), Some(APP), APP, "PLAYING", true);
    let raw = RawDiscoveredService::new(
        "_googlecast._tcp.local.",
        "hub",
        "hub.local.",
        8009,
        vec!["2001:db8::20".parse().unwrap()],
        vec![("md".into(), "Google Nest Hub".into())],
    );
    first.state.discovery.upsert(DiscoveredService::from_raw(
        &raw,
        None,
        std::time::Instant::now() + Duration::from_secs(60),
        None,
    ));
    let mut body = start_body(Some(serde_json::json!({"bus":"program"})));
    body["maintain"] = true.into();
    let (status, created) = start(&first, OPERATOR_TOKEN, body).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["output"], "output-1");
    let second = make_rig(Some(BASE), Some(APP), APP, "PLAYING", true);
    let dir = second.state.boot_model.as_ref().unwrap().state_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        first
            .state
            .boot_model
            .as_ref()
            .unwrap()
            .state_dir()
            .join("cast-intents.json"),
        dir.join("cast-intents.json"),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(12), async {
        while second.state.cast_sessions.list().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(second.state.discovery.snapshot().len(), 0);
    assert_eq!(second.state.cast_sessions.list()[0].output, "output-1");
}

#[tokio::test]
async fn maintained_session_recovers_with_fresh_grant_until_cancelled() {
    let first = rig();
    let mut body = start_body(Some(serde_json::json!({"bus":"program"})));
    body["maintain"] = true.into();
    let (code, session) = start(&first, OPERATOR_TOKEN, body.clone()).await;
    assert_eq!(code, StatusCode::CREATED, "{session}");
    assert_eq!(session["maintain"], true);
    let id = session["id"].as_str().unwrap();
    let token = token_of_only_stream(&first.state);
    let (code, _) = start(&first, OPERATOR_TOKEN, body).await;
    assert_eq!(code, StatusCode::CONFLICT);
    let file = first
        .state
        .boot_model
        .as_ref()
        .unwrap()
        .state_dir()
        .join("cast-intents.json");
    let journal = std::fs::read_to_string(&file).unwrap();
    assert!(!journal.contains(&token) && !journal.contains(OPERATOR_TOKEN));
    // New registry, new actor, same on-disk desired state. The scripted receiver
    // has another sender: verify the worker reports busy without touching it.
    let second = rig();
    let dir = second.state.boot_model.as_ref().unwrap().state_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cast-intents.json"), &journal).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(12), async {
        while second.state.cast_sessions.maintenance.retry(id).is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        second
            .state
            .cast_sessions
            .maintenance
            .retry(id)
            .unwrap()
            .reason,
        "busy"
    );
    assert_ne!(token_of_only_stream(&second.state), token);
    let r = send(
        &second.router,
        delete(&format!("/api/v1/cast/sessions/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert!(second.state.cast_streams.list().is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.join("cast-intents.json")).unwrap(),
        "[]"
    );
    assert!(!sent_payloads(&second.sent)
        .iter()
        .any(|(_, msg)| matches!(msg["type"].as_str(), Some("STOP" | "LOAD" | "LAUNCH"))));
    let denied = rig();
    let dir = denied.state.boot_model.as_ref().unwrap().state_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let mut saved: serde_json::Value = serde_json::from_str(&journal).unwrap();
    saved[0]["owner"] = "key:removed".into();
    std::fs::write(dir.join("cast-intents.json"), saved.to_string()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(12), async {
        while denied.state.cast_sessions.maintenance.retry(id).is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(denied.state.cast_streams.list().is_empty());
    assert_eq!(sent_payloads(&denied.sent).len(), 0);
    let r = send(
        &denied.router,
        delete(&format!("/api/v1/cast/sessions/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
}

const HUB: &str = "0123456789abcdef0123456789abcdef";
const TV: &str = "fedcba9876543210fedcba9876543210";

/// A simulated network: the displays that answer now, and how often it was
/// browsed.
#[derive(Default)]
struct Lan {
    displays: Mutex<Vec<multiview_control::devices::discovery::RawDiscoveredService>>,
    browses: std::sync::atomic::AtomicUsize,
}

impl Lan {
    fn set(&self, displays: &[(&str, &str, &str, &str)]) {
        *self.displays.lock().unwrap() = displays
            .iter()
            .map(|(instance, id, model, address)| {
                multiview_control::devices::discovery::RawDiscoveredService::new(
                    "_googlecast._tcp.local.",
                    *instance,
                    "display.local.",
                    8009,
                    vec![address.parse().unwrap()],
                    vec![
                        ("id".into(), (*id).into()),
                        ("fn".into(), "Lobby".into()),
                        ("md".into(), (*model).into()),
                    ],
                )
            })
            .collect();
    }

    fn browses(&self) -> usize {
        self.browses.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl multiview_control::devices::discovery::DiscoveryBrowser for Lan {
    fn browse(
        &self,
        _service_types: &[String],
        _budget: Duration,
    ) -> Vec<multiview_control::devices::discovery::RawDiscoveredService> {
        self.browses
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Long enough for a concurrent request to attach.
        std::thread::sleep(Duration::from_millis(200));
        self.displays.lock().unwrap().clone()
    }
}

fn lan_rig(displays: &[(&str, &str, &str, &str)]) -> (Rig, Arc<Lan>) {
    let lan = Arc::new(Lan::default());
    lan.set(displays);
    let browser = Arc::clone(&lan);
    let rig = make_browsing_rig(Some(BASE), Some(APP), APP, "PLAYING", true, browser);
    (rig, lan)
}

fn bound_body(id: &str, address: &str) -> serde_json::Value {
    let mut body = start_body(Some(serde_json::json!({"bus":"program"})));
    body["address"] = address.into();
    body["receiver_id"] = id.into();
    body
}

#[tokio::test]
async fn a_receiver_id_finds_the_moved_display_behind_a_cold_cache_and_one_shared_scan() {
    // Both displays have one name. The TV now holds the hub's old address.
    let (rig, lan) = lan_rig(&[
        ("tv", TV, "Chromecast Ultra", "2001:db8::1"),
        ("hub", HUB, "Google Nest Hub", "2001:db8::2"),
    ]);
    let old = "[2001:db8::1]:8009";
    let upper = HUB.to_uppercase();
    let (hub, tv) = tokio::join!(
        start(&rig, OPERATOR_TOKEN, bound_body(&upper, old)),
        start(&rig, OPERATOR_TOKEN, bound_body(TV, "")),
    );
    assert_eq!(hub.0, StatusCode::CREATED, "{}", hub.1);
    assert_eq!(hub.1["address"], "[2001:db8::2]:8009");
    assert_eq!(hub.1["receiver_id"], HUB);
    assert_eq!(hub.1["output"], "output-1", "the hub's own model decides");
    assert_eq!(tv.0, StatusCode::CREATED, "{}", tv.1);
    assert_eq!(tv.1["address"], old);
    assert_eq!(lan.browses(), 1);
    // The row is recent: the next request needs no scan. One display, one session.
    let (status, _) = start(&rig, OPERATOR_TOKEN, bound_body(HUB, "")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(lan.browses(), 1);
    assert_eq!(rig.state.cast_sessions.list().len(), 2);
}

#[tokio::test]
async fn an_unproven_receiver_is_refused_before_any_side_effect() {
    let address = "[2001:db8::1]:8009";
    let (rig, lan) = lan_rig(&[("tv", TV, "Google Nest Hub", "2001:db8::1")]);
    // Same name and the remembered address, but another identity.
    let (status, body) = start(&rig, OPERATOR_TOKEN, bound_body(HUB, address)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    lan.set(&[
        ("hub", HUB, "Google Nest Hub", "2001:db8::2"),
        ("copy", HUB, "Google Nest Hub", "2001:db8::3"),
    ]);
    let (status, body) = start(&rig, OPERATOR_TOKEN, bound_body(HUB, address)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(lan.browses(), 2);
    let (status, _) = start(&rig, OPERATOR_TOKEN, bound_body("Lobby", address)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // A caller that may not see this node's discovery cannot spend a scan.
    let hidden = "site-b.site-b-secret";
    let (status, _) = start(&rig, hidden, bound_body(HUB, address)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut handoff = bound_body(HUB, address);
    handoff["feed"] = serde_json::Value::Null;
    handoff["handoff_stream"] = "cs-1".into();
    handoff["receiver_session"] = "s-1".into();
    let (status, _) = start(&rig, OPERATOR_TOKEN, handoff).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(lan.browses(), 2);
    assert!(rig.state.cast_streams.list().is_empty());
    assert_eq!(rig.state.cast_sessions.list().len(), 0);
    assert_eq!(sent_payloads(&rig.sent).len(), 0);
}

#[tokio::test]
async fn a_maintained_receiver_is_found_again_after_a_restart() {
    let (first, _) = lan_rig(&[("hub", HUB, "Google Nest Hub", "2001:db8::1")]);
    let mut body = bound_body(HUB, "");
    body["maintain"] = true.into();
    let (status, created) = start(&first, OPERATOR_TOKEN, body).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap();
    let journal = std::fs::read_to_string(
        first
            .state
            .boot_model
            .as_ref()
            .unwrap()
            .state_dir()
            .join("cast-intents.json"),
    )
    .unwrap();
    // Off at restart, while another display took its address: only wait.
    let (second, lan) = lan_rig(&[("tv", TV, "Chromecast Ultra", "2001:db8::1")]);
    let dir = second.state.boot_model.as_ref().unwrap().state_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cast-intents.json"), &journal).unwrap();
    let retry = || second.state.cast_sessions.maintenance.retry(id);
    tokio::time::timeout(Duration::from_secs(12), async {
        while retry().is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(retry().unwrap().reason, "network");
    assert!(second.state.cast_streams.list().is_empty());
    assert_eq!(sent_payloads(&second.sent).len(), 0);
    // Back on a new address.
    lan.set(&[
        ("tv", TV, "Chromecast Ultra", "2001:db8::1"),
        ("hub", HUB, "Google Nest Hub", "2001:db8::2"),
    ]);
    tokio::time::timeout(Duration::from_secs(20), async {
        while second.state.cast_sessions.get(id).is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let session = second.state.cast_sessions.get(id).unwrap();
    assert_eq!(session.address, "[2001:db8::2]:8009");
    assert_eq!(session.receiver_id.as_deref(), Some(HUB));
    assert_eq!(session.output, "output-1");
}

async fn shown(rig: &Rig, id: &str) -> (StatusCode, serde_json::Value) {
    let path = format!("/api/v1/cast/sessions/{id}");
    let response = send(&rig.router, support::get(&path, OPERATOR_TOKEN)).await;
    let status = response.status();
    if status == StatusCode::OK {
        (status, body_json(response).await)
    } else {
        (status, serde_json::Value::Null)
    }
}

/// Leave session `id` as the actor's end leaves it.
fn end_session(rig: &Rig, id: &str, mode: &str, at: std::time::Instant) {
    let mut record = rig.state.cast_sessions.get(id).unwrap();
    record.ended = Some(at);
    record.player_state = Some(mode.into());
    record.idle_reason = Some("why".into());
    rig.state.cast_sessions.insert(record);
}

fn ids(rig: &Rig) -> Vec<String> {
    let list = rig.state.cast_sessions.list();
    list.into_iter().map(|r| r.id).collect()
}

#[tokio::test]
async fn a_display_that_stops_fetching_ends_its_session_with_a_reason() {
    let rig = rig();
    let body = start_body(Some(serde_json::json!({"bus":"program"})));
    let (status, doc) = start(&rig, OPERATOR_TOKEN, body).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    assert_eq!(doc.get("ended"), None);
    let id = doc["id"].as_str().unwrap();
    let _ = wait_for_frame(&rig.sent, "LOAD").await;
    rig.ahead.store(91_000, std::sync::atomic::Ordering::SeqCst);
    let (status, doc) = shown(&rig, id).await;
    assert_eq!(status, StatusCode::OK, "still listed without its stream");
    assert_eq!(doc["ended"], true);
    assert_eq!(doc["player_state"], "no-media");
    assert!(doc["idle_reason"]
        .as_str()
        .unwrap()
        .contains("never fetched"));
    assert_eq!(doc["feed"], serde_json::json!({"bus":"program"}));
    let _ = wait_for_frame(&rig.sent, "STOP").await;
    let volume = support::post_json(
        &format!("/api/v1/cast/sessions/{id}/volume"),
        OPERATOR_TOKEN,
        &serde_json::json!({"level_percent": 10}),
    );
    let refused = send(&rig.router, volume).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let gone = send(
        &rig.router,
        delete(&format!("/api/v1/cast/sessions/{id}"), OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(gone.status(), StatusCode::NO_CONTENT);
    assert_eq!(ids(&rig).len(), 0);
}

#[tokio::test]
async fn an_ended_session_frees_its_output_and_display_and_is_forgotten_later() {
    let rig = rig();
    let program = start_body(Some(serde_json::json!({"bus":"program"})));
    let (_, first) = start(&rig, OPERATOR_TOKEN, program).await;
    let first = first["id"].as_str().unwrap().to_owned();
    end_session(&rig, &first, "unreachable", std::time::Instant::now());
    assert_eq!(rig.state.cast_streams.list().len(), 1, "it can still play");
    // The only cast output shows Program for the ended session. Another feed on
    // the same display takes it over.
    let source = start_body(Some(serde_json::json!({"source":"a"})));
    let (status, second) = start(&rig, OPERATOR_TOKEN, source).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let second = second["id"].as_str().unwrap().to_owned();
    assert_eq!(ids(&rig), std::slice::from_ref(&second));
    assert_eq!(rig.state.cast_streams.list().len(), 1);
    // A final failure gives the stream back at once and keeps the reason and
    // what the display reported.
    let token = token_of_only_stream(&rig.state);
    let report = serde_json::json!({"state":"error","error":{"shaka_code":3016}});
    rig.state.cast_streams.report(&token, report).unwrap();
    end_session(&rig, &second, "load-failed", std::time::Instant::now());
    let (status, doc) = shown(&rig, &second).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(doc["idle_reason"], "why");
    assert_eq!(rig.state.cast_streams.list().len(), 0);
    assert_eq!(doc["last_report"]["report"]["error"]["shaka_code"], 3016);
    // A refused start changes nothing.
    let refused = start_body(Some(serde_json::json!({"source":"no-such-source"})));
    let (status, _) = start(&rig, OPERATOR_TOKEN, refused).await;
    assert!(status.is_client_error());
    assert_eq!(ids(&rig), std::slice::from_ref(&second));
    let long_ago = std::time::Instant::now()
        .checked_sub(Duration::from_secs(601))
        .unwrap();
    end_session(&rig, &second, "load-failed", long_ago);
    assert_eq!(shown(&rig, &second).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_ended_session_of_another_caller_stays_and_does_not_block_the_display() {
    let rig = rig();
    let (_, first) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
    let first = first["id"].as_str().unwrap().to_owned();
    end_session(&rig, &first, "load-failed", std::time::Instant::now());
    let stranger = "stranger.stranger-secret";
    let (status, second) = start(&rig, stranger, start_body(None)).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let mut expected = [first, second["id"].as_str().unwrap().to_owned()];
    expected.sort();
    assert_eq!(ids(&rig), expected);
}

#[tokio::test]
async fn a_repeated_transfer_of_an_ended_session_is_new_and_keeps_the_stream() {
    use multiview_control::devices::cast::store::{CastSessionRecord, SessionLaunch};
    let rig = rig();
    let created = support::post_json(
        "/api/v1/cast/streams",
        OPERATOR_TOKEN,
        &serde_json::json!({"feed":{"bus":"program"}}),
    );
    let stream = body_json(send(&rig.router, created).await).await;
    let stream = stream["id"].as_str().unwrap().to_owned();
    // The same transfer, ended.
    rig.state.cast_sessions.insert(CastSessionRecord {
        id: "cast-session-old".into(),
        address: "[2001:db8::99]:8009".into(),
        stream_id: Some(stream.clone()),
        started_unix_ns: Some(1),
        player_state: Some("unreachable".into()),
        ended: Some(std::time::Instant::now()),
        launch: Some(SessionLaunch {
            media: multiview_control::devices::cast::media::CastMediaTarget {
                url: format!("{BASE}/cast/x/master.m3u8"),
                format: multiview_control::devices::cast::media::HlsSegmentFormat::Fmp4,
            },
            app_id: CastAppId::DEFAULT_MEDIA_RECEIVER,
            title: "TV".into(),
            handoff: Some("s-1".into()),
        }),
        ..CastSessionRecord::default()
    });
    let body = serde_json::json!({
        "address": "[2001:db8::99]:8009", "handoff_stream": stream, "receiver_session": "s-1"
    });
    // This scripted display never proves the transfer, so there is no answer
    // for 25 s. The old session would be acknowledged at once.
    let answer = start(&rig, OPERATOR_TOKEN, body);
    let answer = tokio::time::timeout(Duration::from_secs(1), answer).await;
    assert!(answer.is_err(), "{answer:?}");
    assert!(rig.state.cast_sessions.get("cast-session-old").is_none());
    assert_eq!(
        rig.state.cast_streams.list().len(),
        1,
        "the sender keeps it"
    );
}

#[tokio::test]
async fn an_expired_stream_never_ends_a_maintained_session() {
    let rig = rig();
    let mut body = start_body(Some(serde_json::json!({"bus":"program"})));
    body["maintain"] = true.into();
    let (status, doc) = start(&rig, OPERATOR_TOKEN, body).await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let id = doc["id"].as_str().unwrap();
    rig.ahead.store(91_000, std::sync::atomic::Ordering::SeqCst);
    let (status, doc) = shown(&rig, id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(doc["maintain"], true);
    assert_eq!(doc.get("ended"), None);
}

#[tokio::test]
async fn an_expired_stream_says_which_limit_ended_the_cast() {
    // A display that fetched: 61 s without a fetch, or 12 hours of them.
    for (hours, why) in [(0, "no longer fetches"), (12, "12 hour limit")] {
        let rig = rig();
        let (status, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
        assert_eq!(status, StatusCode::CREATED, "{doc}");
        let id = doc["id"].as_str().unwrap();
        let token = token_of_only_stream(&rig.state);
        let fetch = || {
            Request::get(format!("/cast/{token}/master.m3u8"))
                .body(Body::empty())
                .unwrap()
        };
        let mut ahead = 0;
        assert_eq!(send(&rig.router, fetch()).await.status(), StatusCode::OK);
        while ahead < hours * 3_600_000 {
            ahead += 50_000;
            rig.ahead.store(ahead, std::sync::atomic::Ordering::SeqCst);
            let _ = send(&rig.router, fetch()).await;
        }
        rig.ahead
            .store(ahead + 61_000, std::sync::atomic::Ordering::SeqCst);
        let (status, doc) = shown(&rig, id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(doc["ended"], true);
        assert!(doc["idle_reason"].as_str().unwrap().contains(why), "{doc}");
    }
}

#[tokio::test]
async fn a_report_outlives_the_stream_of_an_unreachable_session() {
    let rig = rig();
    let (_, doc) = start(&rig, OPERATOR_TOKEN, start_body(None)).await;
    let id = doc["id"].as_str().unwrap().to_owned();
    let token = token_of_only_stream(&rig.state);
    let report = serde_json::json!({"state":"error","error":{"shaka_code":1001}});
    rig.state.cast_streams.report(&token, report).unwrap();
    end_session(&rig, &id, "unreachable", std::time::Instant::now());
    rig.ahead.store(91_000, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..2 {
        let (status, doc) = shown(&rig, &id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(doc["idle_reason"], "why", "the first reason stays");
        assert_eq!(doc["last_report"]["report"]["error"]["shaka_code"], 1001);
    }
    // An unknown output refuses the start and changes nothing.
    let mut body = start_body(None);
    body["output"] = "no-such-output".into();
    let (status, _) = start(&rig, OPERATOR_TOKEN, body).await;
    assert!(status.is_client_error());
    assert_eq!(ids(&rig), [id]);
}
