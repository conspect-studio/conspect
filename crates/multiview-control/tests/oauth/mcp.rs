//! A connected app calling `/mcp`: the challenge, the authority it gets, and
//! that its token works nowhere else.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use multiview_compositor::pipeline::Nv12Image;
use multiview_config::{MultiviewConfig, StartMode};
use multiview_control::boot_model::BootModel;
use multiview_control::error::{ControlError, ControlResult};
use multiview_control::output_routing::{
    AudioPlanCost, OutputOutcome, OutputRouting, OutputTakeRequest, PlanCost, PlanRefusal,
    RoutedAudio, RoutedFeed, RoutingLive, TakeSubmitError,
};
use multiview_control::player_load::{
    ArtifactRef, LoadOperation, LoadThen, PlayerLoadProvider, PlayerStatus,
};
use multiview_control::whep_output::WhepOutputAuth;
use multiview_control::whip::WhipAuth;
use multiview_control::{
    router, router_with, AppState, Principal, SourceDemandLease, SourceDemandPhase,
    SourceDemandProvider, SourceDemandView, StopRefusal, Surface,
};
use multiview_core::color::ColorInfo;
use multiview_core::layout::{Canvas, Cell, Layout};
use multiview_core::switcher::SourceRef;
use multiview_core::time::MediaTime;
use multiview_engine::switcher::SwitcherState;
use multiview_engine::switcher_control::{ProviderStatus, ScenePair, SwitcherControl};
use multiview_framestore::{NoSignalPolicy, TileStore, TileThresholds};
use serde_json::{json, Value};

use super::fixture::*;
use super::support::{send, ADMIN_TOKEN, OPERATOR_TOKEN, VIEWER_TOKEN};

const CHALLENGE_401: &str = "Bearer resource_metadata=\
\"https://conspect.example/.well-known/oauth-protected-resource/mcp\"";

fn rpc(token: Option<&str>, method: &str, params: Value) -> Request<Body> {
    let mut request = Request::post("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header("mcp-protocol-version", "2025-11-25");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    request.body(Body::from(body.to_string())).unwrap()
}

fn invoke(token: &str, arguments: Value) -> Request<Body> {
    let params = json!({"name":"invoke_operation","arguments":arguments});
    rpc(Some(token), "tools/call", params)
}

async fn called(app: &Router, token: &str, arguments: Value) -> Value {
    let done = answer(app, invoke(token, arguments)).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.text);
    done.json()["result"]["structuredContent"].clone()
}

#[tokio::test]
async fn the_401_names_the_metadata_only_where_sign_in_is_served() {
    let f = fixture();
    let ping = |token| rpc(token, "ping", json!({}));
    let none = f.send(ping(None)).await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);
    assert_eq!(none.header("www-authenticate"), CHALLENGE_401);
    for token in ["junk", "operator-key.wrong"] {
        let bad = f.send(ping(Some(token))).await;
        assert_eq!(bad.status, StatusCode::UNAUTHORIZED);
        let challenge = bad.header("www-authenticate");
        assert!(challenge.starts_with("Bearer error=\"invalid_token\", resource_metadata="));
    }
    let tokens = f.sign_in(OPERATOR_TOKEN, "view").await;
    let mut off = f.state.clone();
    off.oauth = None;
    let no_origin = f.state.clone().with_base_document(json!({}));
    for (name, app) in [
        ("admin listener", router(f.state.clone())),
        ("off", router_with(off, Surface::FrontDoor)),
        ("no origin", router_with(no_origin, Surface::FrontDoor)),
    ] {
        for token in [None, Some("junk"), Some(tokens.access.as_str())] {
            let plain = answer(&app, ping(token)).await;
            assert_eq!(plain.status, StatusCode::UNAUTHORIZED, "{name}");
            assert_eq!(plain.header("www-authenticate"), "Bearer", "{name}");
        }
    }
    // Without authentication `/mcp` is closed, so there is no challenge.
    let open = f.state.clone().with_auth_disabled(true);
    let closed = answer(&router_with(open, Surface::FrontDoor), ping(None)).await;
    assert_eq!(closed.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!closed.headers.contains_key("www-authenticate"));
}

#[tokio::test]
async fn access_and_refresh_tokens_and_static_keys_on_the_front_door() {
    let f = fixture();
    let tokens = f.sign_in(OPERATOR_TOKEN, "view").await;
    let status = |token: String| {
        let f = &f;
        async move { f.send(rpc(Some(&token), "ping", json!({}))).await.status }
    };
    assert_eq!(status(tokens.access.clone()).await, StatusCode::OK);
    assert_eq!(status(OPERATOR_TOKEN.to_owned()).await, StatusCode::OK);
    assert_eq!(status(tokens.refresh).await, StatusCode::UNAUTHORIZED);
    f.clock.advance(900);
    assert_eq!(status(tokens.access).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn authority_follows_the_parent_key_on_every_request() {
    let f = fixture_with(|state| {
        let players = multiview_control::InMemoryMediaPlayerStore::new();
        let input = serde_json::from_value(json!({"name":"vt","body":{"id":"vt-1"}})).unwrap();
        multiview_control::ResourceRepository::create(&players, "vt-1", input).unwrap();
        state.with_media_player_store(Arc::new(players))
    });
    let play = |key: &str| json!({"operation":"player_play","id":"vt-1","confirm":true,"idempotencyKey":key});
    let keys = &f.state.api_keys;
    let operate = f.sign_in(OPERATOR_TOKEN, "operate").await.access;
    let view = f.sign_in(OPERATOR_TOKEN, "view").await.access;
    assert_eq!(called(&f.front, &operate, play("a")).await["status"], 202);
    assert_eq!(called(&f.front, &view, play("a")).await["status"], 403);

    let original = keys.principal_for_key("operator-key").unwrap();
    let mut changed = original.clone();
    changed.scoped_object_ids = Some(vec!["other".to_owned()]);
    keys.set_principal("operator-key", changed);
    assert_eq!(called(&f.front, &operate, play("b")).await["status"], 403);
    let mut changed = original.clone();
    changed.role = multiview_control::Role::Viewer;
    keys.set_principal("operator-key", changed);
    assert_eq!(called(&f.front, &operate, play("c")).await["status"], 403);
    keys.set_principal("operator-key", original);
    assert_eq!(called(&f.front, &operate, play("d")).await["status"], 202);

    keys.revoke("operator-key");
    let gone = f.send(rpc(Some(&operate), "ping", json!({}))).await;
    assert_eq!(gone.status, StatusCode::UNAUTHORIZED);
}

/// Every REST operation in the API document, plus the media and realtime
/// routes, answers a connected app's token exactly as it answers junk.
#[tokio::test]
async fn no_other_route_accepts_the_token() {
    let f = fixture();
    let token = f.sign_in(ADMIN_TOKEN, "operate").await.access;
    let mut routes = api_routes(&f.front).await;
    for path in [
        "/api/v1/whip/x",
        "/api/v1/whep/x",
        "/api/v1/ws/ticket",
        "/api/v1/preview/program/whep",
    ] {
        routes.push(("POST".to_owned(), path.to_owned()));
    }
    for path in ["/api/v1/ws", "/api/v1/events", "/x-nmos/node/v1.3/self"] {
        routes.push(("GET".to_owned(), path.to_owned()));
    }
    let mut refused = 0;
    for (method, path) in &routes {
        let ask = |token: &str| {
            Request::builder()
                .method(method.as_str())
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap()
        };
        let with_grant = send(&f.front, ask(&token)).await.status();
        let with_junk = send(&f.front, ask("junk")).await.status();
        assert_eq!(with_grant, with_junk, "{method} {path}");
        refused += usize::from(with_grant == StatusCode::UNAUTHORIZED);
    }
    assert!(refused > 150, "only {refused} of {} are 401", routes.len());
}

/// (method, path) of every operation in the served API document.
async fn api_routes(app: &Router) -> Vec<(String, String)> {
    let document = answer(app, get("/api/v1/openapi.json")).await.json();
    let mut routes = Vec::new();
    for (path, item) in document["paths"].as_object().unwrap() {
        let mut concrete = String::new();
        let mut rest = path.as_str();
        while let Some((before, after)) = rest.split_once('{') {
            concrete.push_str(before);
            concrete.push('1');
            rest = after.split_once('}').unwrap().1;
        }
        concrete.push_str(rest);
        for method in item.as_object().unwrap().keys() {
            if matches!(method.as_str(), "get" | "post" | "put" | "patch" | "delete") {
                routes.push((method.to_uppercase(), concrete.clone()));
            }
        }
    }
    assert!(routes.len() > 200, "{}", routes.len());
    routes
}

/// A media endpoint without a token of its own: only a Conspect key opens it.
struct Media;

fn admit(key: bool) -> Result<(String, String), ()> {
    key.then(|| ("session".to_owned(), "v=0\r\n".to_owned()))
        .ok_or(())
}

impl multiview_control::WhipProvider for Media {
    fn negotiate(
        &self,
        _: &str,
        _: &str,
        auth: &WhipAuth,
    ) -> Result<multiview_control::WhipAnswer, multiview_control::WhipReject> {
        admit(auth.write_key)
            .map(|(session_id, sdp)| multiview_control::WhipAnswer { session_id, sdp })
            .map_err(|()| multiview_control::WhipReject::Unauthorized)
    }
    fn release(&self, _: &str, _: &str, auth: &WhipAuth) -> bool {
        auth.write_key
    }
    fn active_sessions(&self) -> usize {
        0
    }
}

impl multiview_control::WhepOutputProvider for Media {
    fn negotiate(
        &self,
        _: &str,
        _: &str,
        auth: &WhepOutputAuth,
    ) -> Result<multiview_control::WhepOutputAnswer, multiview_control::WhepOutputReject> {
        admit(auth.view_key)
            .map(|(session_id, sdp)| multiview_control::WhepOutputAnswer { session_id, sdp })
            .map_err(|()| multiview_control::WhepOutputReject::Unauthorized)
    }
    fn release(&self, _: &str, _: &str, auth: &WhepOutputAuth) -> bool {
        auth.view_key
    }
    fn active_sessions(&self) -> usize {
        0
    }
}

/// A real WebSocket handshake over a socket, and WHIP/WHEP with a control.
#[tokio::test]
async fn websocket_whip_and_whep_refuse_the_token() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let f = fixture_with(|state| {
        state
            .with_whip(Arc::new(Media))
            .with_whep_output(Arc::new(Media))
    });
    let token = f.sign_in(OPERATOR_TOKEN, "operate").await.access;
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(multiview_control::serve_router(
        listener,
        f.front.clone(),
        std::future::pending::<()>(),
    ));
    let status = |request: String| async move {
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(request.as_bytes()).await.unwrap();
        let mut head = [0_u8; 12];
        tcp.read_exact(&mut head).await.unwrap();
        String::from_utf8_lossy(&head[9..]).parse::<u16>().unwrap()
    };
    let upgrade = |token: &str| {
        format!(
            "GET /api/v1/ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Authorization: Bearer {token}\r\n\r\n"
        )
    };
    let offer = |path: &str, token: &str| {
        format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/sdp\r\n\
             Content-Length: 5\r\nAuthorization: Bearer {token}\r\n\r\nv=0\r\n"
        )
    };
    assert_eq!(status(upgrade(OPERATOR_TOKEN)).await, 101);
    assert_eq!(status(upgrade(&token)).await, 401);
    for path in ["/api/v1/whip/x", "/api/v1/whep/x"] {
        assert_eq!(status(offer(path, OPERATOR_TOKEN)).await, 201, "{path}");
        assert_eq!(status(offer(path, &token)).await, 401, "{path}");
    }
    server.abort();
}

#[tokio::test]
async fn the_per_key_limit_counts_the_grant_on_its_own() {
    let mut limits = multiview_config::limits::ManagementLimits::default();
    limits.per_api_key.burst = 3;
    limits.per_api_key.refill_per_sec = 1;
    let ping = |token: &str| rpc(Some(token), "ping", json!({}));
    let mut others = Vec::new();
    for _ in 0..APART {
        let f = fixture_with(|state| state.with_limits(&limits));
        let first = f.sign_in(OPERATOR_TOKEN, "view").await.access;
        let second = f.sign_in(OPERATOR_TOKEN, "view").await.access;
        // Three at once, then one for each second that really passes: this
        // limit has no test clock, and a loaded host can be slow.
        let (start, mut passed) = (std::time::Instant::now(), 0);
        let limited = loop {
            let answer = f.send(ping(&first)).await;
            if answer.status != StatusCode::OK {
                break answer;
            }
            passed += 1;
            assert!(passed <= 3 + start.elapsed().as_secs());
        };
        assert!(passed >= 3);
        assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(limited.headers.contains_key("retry-after"));
        let grant = f.send(ping(&second)).await.status;
        others.push([grant, f.send(ping(OPERATOR_TOKEN)).await.status]);
    }
    // Another grant of the same key, and the key itself, are not affected.
    assert!(others.contains(&[StatusCode::OK; 2]), "{others:?}");
}

#[tokio::test]
async fn the_server_card_describes_both_ways_in() {
    let f = fixture();
    let card = |app: Router| async move {
        let card = answer(&app, get("/mcp/server-card")).await.json();
        card["remotes"][0]["headers"][0].clone()
    };
    let front = card(f.front.clone()).await;
    assert_eq!(front["isRequired"], false);
    let text = front["variables"]["token"]["description"].as_str().unwrap();
    assert!(text.contains("browser sign-in") && text.contains("bearer"));
    let admin = card(router(f.state.clone())).await;
    assert_eq!(admin["isRequired"], true);
}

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
id = "b"
kind = "test"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "a"
[[media_players]]
id = "vt-1"
[[salvos]]
id = "salvo-1"
[[salvos.sources]]
cell = "cell_a"
input_id = "b"
[[outputs]]
kind = "hls"
path = "/tmp/oauth-mcp-test/index.m3u8"
codec = "mpeg2video"
segment_ms = 1000
"##;

struct Lease;
impl SourceDemandLease for Lease {}

struct Demand;
impl SourceDemandProvider for Demand {
    fn status(&self, id: &str) -> SourceDemandView {
        SourceDemandView::idle(id)
    }
    fn active(&self) -> Vec<SourceDemandView> {
        Vec::new()
    }
    fn preview_lease(&self, _: &str, _: &str) -> Option<Box<dyn SourceDemandLease>> {
        Some(Box::new(Lease))
    }
    fn touch_preview(&self, _: &str) -> Option<SourceDemandPhase> {
        None
    }
    fn start_source(&self, _: &str) -> bool {
        true
    }
    fn stop_source(&self, _: &str) -> Result<(), StopRefusal> {
        Ok(())
    }
}

#[derive(Default)]
struct Routing {
    takes: AtomicUsize,
    relays: AtomicUsize,
}

impl OutputRouting for Routing {
    fn plan(&self, _: &str, _: &RoutedFeed) -> Result<PlanCost, PlanRefusal> {
        Ok(PlanCost {
            needs_encoder: false,
            sessions_in_use: 0,
            sessions_max: None,
            encoder_full: false,
            needs_aux_canvas: false,
        })
    }
    fn plan_audio(
        &self,
        _: &str,
        _: Option<&RoutedFeed>,
        _: Option<&RoutedAudio>,
    ) -> Result<AudioPlanCost, PlanRefusal> {
        Ok(AudioPlanCost::default())
    }
    fn try_take(&self, _: OutputTakeRequest) -> Result<(), TakeSubmitError> {
        self.takes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn snapshot(&self) -> Option<RoutingLive> {
        None
    }
    fn subscribe_outcomes(&self) -> Option<Receiver<OutputOutcome>> {
        self.relays.fetch_add(1, Ordering::SeqCst);
        None
    }
}

fn scene(id: &str) -> Arc<Layout> {
    Arc::new(Layout {
        name: id.into(),
        canvas: Canvas {
            width: 64,
            height: 64,
            fps_num: 25,
            fps_den: 1,
        },
        cells: vec![Cell {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            source: Some(id.into()),
            ..Cell::default()
        }],
    })
}

/// A switcher whose Program and Preview have pictures.
fn switcher() -> (
    SwitcherControl,
    multiview_engine::switcher_control::SwitcherTickDriver,
) {
    let (handle, mut driver) = SwitcherControl::new(SwitcherState::new(
        SourceRef::new("a"),
        SourceRef::new("b"),
        vec![],
    ));
    handle
        .set_scenes(ScenePair {
            version: 1,
            program: scene("a"),
            preview: scene("b"),
        })
        .unwrap();
    let thresholds = TileThresholds::from_millis(500, 2_000, 10_000).unwrap();
    let stores = ["a", "b"].map(|id| {
        let store = Arc::new(TileStore::new(id, thresholds, NoSignalPolicy::Slate));
        let color = ColorInfo::default().resolve_defaults(64, 64);
        let image = Nv12Image::solid(64, 64, 128, 128, 128, color).unwrap();
        store.publish(image, MediaTime::ZERO);
        (id.to_owned(), store)
    });
    driver.set_prime_stores(stores.into_iter().collect());
    driver.advertise_auto();
    driver.publish_provider_status(ProviderStatus {
        scene_version: 1,
        last_tick: 0,
        width: 64,
        height: 64,
        fps_num: 25,
        fps_den: 1,
    });
    // One frame has gone out, so there is a state to read.
    let tick = multiview_engine::clock::Tick {
        index: 1,
        pts: MediaTime::ZERO,
    };
    driver.drain_at_tick(tick);
    driver.commit_composed_tick(tick);
    (handle, driver)
}

struct Players;
impl PlayerLoadProvider for Players {
    fn load(
        &self,
        _: &str,
        _: &Principal,
        _: &str,
        _: ArtifactRef,
        _: LoadThen,
        _: multiview_control::web_capture::ArtifactLease,
    ) -> ControlResult<LoadOperation> {
        Err(ControlError::EngineBusy)
    }
    fn operation(&self, _: &str, _: &Principal, _: u64) -> ControlResult<LoadOperation> {
        Err(ControlError::EngineBusy)
    }
    fn status(&self, _: &str, _: &Principal) -> ControlResult<PlayerStatus> {
        Ok(PlayerStatus {
            generation: 0,
            source_id: None,
            cadence_num: None,
            cadence_den: None,
            width: None,
            height: None,
            has_audio: None,
            duration_frames: None,
            transport: "stopped".to_owned(),
            position_frames: 0,
            fault: None,
            exit_armed: false,
        })
    }
}

/// A state on which every allowlisted operation can succeed.
fn running(state: AppState, dir: &std::path::Path, routing: Arc<Routing>) -> AppState {
    let config = MultiviewConfig::load_from_toml(DOC).unwrap();
    config.validate().unwrap();
    let mut document = serde_json::to_value(&config).unwrap();
    document["network"] = network()["network"].clone();
    let mut state = state;
    state.player_load = Arc::new(Players);
    state
        .with_seeded_resources(multiview_control::seed_resources(&config).unwrap())
        .with_base_document(document)
        .with_boot_model(Arc::new(BootModel::new(
            dir.join("boot.toml"),
            config.clone(),
            config,
            StartMode::Boot,
            false,
            None,
        )))
        .with_source_demand(Arc::new(Demand))
        .with_output_routing(routing)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_allowlisted_operation_works_through_a_grant() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let routing = Arc::new(Routing::default());
    let (handle, _driver) = switcher();
    let f = fixture_with(|state| running(state, &dir, routing.clone()).with_switcher(handle));
    let token = f.sign_in(OPERATOR_TOKEN, "operate").await.access;
    let grant = f.oauth.grants()[0].id.key_id();
    let tool = |name: &str, arguments: Value| {
        let params = json!({"name":name,"arguments":arguments});
        let request = rpc(Some(&token), "tools/call", params);
        let f = &f;
        async move {
            let done = f.send(request).await;
            assert_eq!(done.status, StatusCode::OK, "{}", done.text);
            done.json()["result"]["structuredContent"].clone()
        }
    };
    let layouts = tool("invoke_operation", json!({"operation":"layout_list"})).await;
    let layout = layouts["body"][0]["id"].as_str().unwrap().to_owned();

    // The served allowlist, not a copy of it: a new operation must be added here.
    let listed = tool("search_operations", json!({})).await;
    let operations = listed["operations"].as_array().unwrap().clone();
    assert!(operations.len() >= 23, "{}", operations.len());
    let mut writes = 0;
    for operation in operations {
        let name = operation["operation"].as_str().unwrap();
        let route = json!({"target":{"kind":"output","output":"output-0","stream":"video"},
            "feed":{"bus":"program"}});
        let switch = |action: &str| {
            let mut body = json!({"me":"me1","program":"main","action":action});
            match action {
                "select_preview" => body["source"] = json!("b"),
                "auto" => body["duration_frames"] = json!(10),
                _ => {}
            }
            body
        };
        let mut arguments = match name {
            "layout_get" => json!({"id":layout}),
            "source_status_get" | "source_start" | "source_stop" | "input_streams" => {
                json!({"id":"a"})
            }
            "player_status_get" | "player_play" | "player_pause" | "player_stop" => {
                json!({"id":"vt-1"})
            }
            "salvo_get" => json!({"id":"salvo-1"}),
            "switcher_get" => json!({"id":"me1"}),
            "output_plan" | "output_take" => json!({"body":route}),
            "switcher_select_preview" => json!({"body":switch("select_preview")}),
            "switcher_plan" | "switcher_cut" => json!({"body":switch("cut")}),
            "switcher_auto" => json!({"body":switch("auto")}),
            "layout_list" | "source_status_list" | "output_list" | "routing_get"
            | "player_list" | "salvo_list" => json!({}),
            other => panic!("operation {other} has no case in this test"),
        };
        arguments["operation"] = json!(name);
        let described = tool("describe_operation", json!({"operation":name})).await;
        let fields = &described["arguments"]["properties"];
        let write = operation["mutates"] == true;
        let replays = fields.get("idempotencyKey").is_some();
        if write {
            arguments["confirm"] = json!(true);
        }
        if replays {
            arguments["idempotencyKey"] = json!(format!("key-{name}"));
        }
        let before = f.state.audit.list(None).unwrap().len();
        let first = tool("invoke_operation", arguments.clone()).await;
        let status = first["status"].as_u64().unwrap();
        // No probe runs here, so this one read has no inventory yet.
        let expected = if name == "input_streams" {
            409..410
        } else {
            200..300
        };
        assert!(expected.contains(&status), "{name}: {first}");
        if replays {
            let again = tool("invoke_operation", arguments).await;
            assert_eq!(again["status"], first["status"], "{name}");
            assert_eq!(
                again["body"]["operation_id"], first["body"]["operation_id"],
                "{name} must replay"
            );
            assert!(first["body"]["operation_id"].is_string(), "{name}");
        }
        let entries = f.state.audit.list(None).unwrap();
        assert_eq!(entries.len() - before, usize::from(write), "{name}");
        if write {
            writes += 1;
            assert_eq!(entries[0].actor, grant, "{name}");
            assert_eq!(entries[0].parent_key_id.as_deref(), Some("operator-key"));
        }
    }
    assert_eq!(writes, 9);
    assert_eq!(routing.takes.load(Ordering::SeqCst), 1);

    // The same idempotency key of the parent key is a different operation.
    let own = json!({"operation":"player_play","id":"vt-1","confirm":true,
        "idempotencyKey":"key-player_play"});
    let before = f.state.audit.list(None).unwrap().len();
    called(&f.front, OPERATOR_TOKEN, own).await;
    let entries = f.state.audit.list(None).unwrap();
    assert_eq!(entries.len(), before + 1);
    assert_eq!(entries[0].actor, "operator-key");
    assert_eq!(entries[0].parent_key_id, None);
}

struct Counters(AtomicUsize);
impl multiview_control::program_metrics::ProgramMetricsSource for Counters {
    fn read(&self) -> Option<multiview_control::program_metrics::ProgramCounters> {
        self.0.fetch_add(1, Ordering::SeqCst);
        None
    }
}

/// The front-door router shares the admin router's state, and starts none of
/// its background tasks again.
#[tokio::test(start_paused = true)]
async fn the_front_door_router_starts_no_second_relay_or_sampler() {
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let routing = Arc::new(Routing::default());
    let counters = Arc::new(Counters(AtomicUsize::new(0)));
    let f = fixture_with(|state| {
        running(state, &dir, routing.clone()).with_program_metrics(counters.clone())
    });
    // The fixture built the front door only: nothing runs yet.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(counters.0.load(Ordering::SeqCst), 0);
    assert_eq!(routing.relays.load(Ordering::SeqCst), 0);
    let _admin = router(f.state.clone());
    let _front = router_with(f.state.clone(), Surface::FrontDoor);
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert_eq!(counters.0.load(Ordering::SeqCst), 5, "one sample a second");
    assert_eq!(routing.relays.load(Ordering::SeqCst), 1);
}

/// The two routers answer alike, except for browser sign-in.
#[tokio::test]
async fn the_front_door_differs_from_the_admin_listener_only_in_sign_in() {
    let f = fixture();
    let admin = router(f.state.clone());
    let mut routes = api_routes(&f.front).await;
    // Mutations would change the shared state between the two requests; an
    // anonymous one stops at the credential check.
    for path in [
        "/",
        "/docs",
        "/asyncapi.json",
        "/api/v1/openapi.json",
        "/api/v1/auth/status",
        "/api/v1/nope",
        "/x-nmos/node/v1.3/self",
        "/mcp",
        "/mcp/server-card",
        "/mcp/docs",
        "/mcp/skills/conspect-control/SKILL.md",
        "/.well-known/api-catalog",
        "/.well-known/ai-catalog.json",
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
        "/.well-known/oauth-authorization-server",
        "/oauth/authorize",
        "/tls-setup",
        "/api/v1/tls/status",
    ] {
        routes.push(("GET".to_owned(), path.to_owned()));
    }
    for path in ["/oauth/authorize", "/oauth/token", "/oauth/revoke", "/mcp"] {
        routes.push(("POST".to_owned(), path.to_owned()));
    }
    let mut differ = Vec::new();
    for (method, path) in &routes {
        let tokens: &[Option<&str>] = if method == "GET" {
            &[None, Some(VIEWER_TOKEN), Some(ADMIN_TOKEN)]
        } else {
            &[None]
        };
        let ask = |token: Option<&str>| {
            let mut request = Request::builder().method(method.as_str()).uri(path);
            if let Some(token) = token {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            request.body(Body::empty()).unwrap()
        };
        for token in tokens {
            let front = send(&f.front, ask(*token)).await.status();
            let back = send(&admin, ask(*token)).await.status();
            if front != back {
                differ.push(format!("{method} {path} {back} {front}"));
                break;
            }
        }
    }
    differ.sort();
    assert_eq!(
        differ,
        [
            "GET /.well-known/oauth-authorization-server 404 Not Found 200 OK",
            "GET /.well-known/oauth-protected-resource 404 Not Found 200 OK",
            "GET /.well-known/oauth-protected-resource/mcp 404 Not Found 200 OK",
            "GET /oauth/authorize 404 Not Found 400 Bad Request",
            "POST /oauth/authorize 404 Not Found 403 Forbidden",
            "POST /oauth/revoke 404 Not Found 400 Bad Request",
            "POST /oauth/token 404 Not Found 400 Bad Request",
        ]
    );
}
