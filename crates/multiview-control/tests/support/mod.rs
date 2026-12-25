//! Shared test scaffolding: build an `AppState` + router with a seeded API-key
//! store and an in-memory repository, and helpers to drive real HTTP requests
//! through the router via `tower::ServiceExt::oneshot`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
// This module is shared by several integration-test binaries; each binary uses
// a different subset of the helpers, so any given binary sees some as unused.
// These allows are scoped to the test support module only.
#![allow(dead_code, unreachable_pub)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, Response};
use axum::Router;
use http_body_util::BodyExt;
use multiview_control::{
    command_bus, AlarmRepository, ApiKeyStore, AppState, CommandReceiver, EngineStateSnapshot,
    InMemoryAlarmStore, InMemoryRepository, InMemorySalvoStore, InMemoryWarningStore, NmosRegistry,
    Principal, Role, SalvoRepository, TallyMirror, WarningRepository,
};
use multiview_core::time::MediaTime;
use multiview_engine::EnginePublisher;
use multiview_events::Event;
use tower::ServiceExt;

/// The HMAC pepper used by the test API-key store.
pub const PEPPER: &[u8] = b"test-pepper-do-not-use-in-prod";

/// Test API keys: `<key_id>.<secret>` Bearer tokens with known roles.
pub const ADMIN_TOKEN: &str = "admin-key.admin-secret-abc";
pub const OPERATOR_TOKEN: &str = "operator-key.operator-secret-def";
pub const VIEWER_TOKEN: &str = "viewer-key.viewer-secret-ghi";
/// An operator scoped to a single object id (`scoped-layout`) for BOLA tests.
pub const SCOPED_TOKEN: &str = "scoped-key.scoped-secret-jkl";
/// An operator scoped to a single **output** id (`wall-1`) for per-output BOLA
/// tests: it may address head `wall-1` but is denied any other head.
pub const OUTPUT_SCOPED_TOKEN: &str = "out-scoped-key.out-scoped-secret-mno";
/// An operator scoped to the object allowlist `["cast-session-savable",
/// "dev-savable"]` for the cast-save positive path: it owns BOTH the fixture
/// session id and the promoted device id, so a save-as-device promotion of that
/// session into that device passes both per-object authorizations (proving the
/// save guard does not over-restrict a properly-scoped principal).
pub const CAST_SAVE_SCOPED_TOKEN: &str = "cast-save-key.cast-save-secret-pqr";
/// An operator scoped to a single discovery **domain** (`site-a`) and nothing
/// else (no object/output scope) for the discovery-domain BOLA axis (ADR-W026).
/// Used by the whole-system guard tests: a principal restricted on the discovery
/// axis alone must still be denied whole-system artifacts.
pub const DISCOVERY_SCOPED_TOKEN: &str = "disco-scoped-key.disco-scoped-secret-stu";
/// An operator scoped to the object allowlist `["tile:2", "main-profile",
/// "in-cell"]` for the tally per-object-authz BOLA tests (SEC-xx): it owns the
/// tally target `tile:2` (the `target_key` form an override/mirror row is
/// checked against), the profile id `main-profile`, and the cell `in-cell` an
/// `index_cells` rule may reference — exercising all three object ids a tally
/// request can carry.
pub const TALLY_SCOPED_TOKEN: &str = "tally-scoped-key.tally-scoped-secret-yz1";
/// An **admin**, scoped to the same allowlist as [`TALLY_SCOPED_TOKEN`], for
/// `DELETE /tally/profiles/{id}` BOLA tests (that route requires
/// [`Role::Administer`], which a plain `Operator` can never reach regardless
/// of scope).
pub const TALLY_SCOPED_ADMIN_TOKEN: &str = "tally-scoped-admin-key.tally-scoped-admin-secret-yz2";

/// A fixed, deterministic acknowledgement timestamp used in tests.
pub const ACK_NANOS: i64 = 1_700_000_000_000_000_000;

/// A built test harness: the router plus the engine publisher and command
/// receiver so a test can drive both sides of the isolation channels.
pub struct Harness {
    pub router: Router,
    pub engine: Arc<EnginePublisher<EngineStateSnapshot, Event>>,
    pub commands: CommandReceiver,
    /// The shared alarm store the router reads/writes — also the ingest sink, so
    /// a test can publish an engine alarm event and observe it over HTTP.
    pub alarms: Arc<dyn AlarmRepository>,
    /// The shared health-warning store the router reads — also the warning-ingest
    /// sink, so a test can publish an engine `health.warning.*` event and read it
    /// over `GET /api/v1/health`.
    pub warnings: Arc<dyn WarningRepository>,
    /// The shared salvo store the router reads/writes (so a test can seed a
    /// definition and exercise CRUD + arm/take over HTTP).
    pub salvos: Arc<dyn SalvoRepository>,
    /// The shared resolved-tally mirror the router reads — also the tally ingest
    /// sink, so a test can publish an engine tally event and read it over HTTP.
    pub tally: Arc<TallyMirror>,
    /// The shared NMOS registry the router serves, so a test can seed
    /// node/device/sender/receiver resources and exercise the NMOS Node API.
    pub nmos: Arc<NmosRegistry>,
    /// The shared bounded log-tail ring the router reads (ADR-0060): a test can
    /// push structured records and read them back over `GET /api/v1/logs`.
    pub logs: Arc<multiview_telemetry::LogRing>,
}

/// Build an API-key store seeded with the four known test keys.
pub fn seeded_keys() -> ApiKeyStore {
    seeded_keys_with(None)
}

/// [`seeded_keys`] whose keys can also approve connected apps (#1072).
pub fn seeded_keys_with(oauth_pepper: Option<multiview_control::oauth::MacKey>) -> ApiKeyStore {
    let mut keys = ApiKeyStore::new(PEPPER.to_vec()).with_oauth_pepper(oauth_pepper);
    keys.register(
        "admin-key",
        "admin-secret-abc",
        Principal {
            key_id: "admin-key".to_owned(),
            role: Role::Admin,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "operator-key",
        "operator-secret-def",
        Principal {
            key_id: "operator-key".to_owned(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "viewer-key",
        "viewer-secret-ghi",
        Principal {
            key_id: "viewer-key".to_owned(),
            role: Role::Viewer,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "scoped-key",
        "scoped-secret-jkl",
        Principal {
            key_id: "scoped-key".to_owned(),
            role: Role::Operator,
            scoped_object_ids: Some(vec!["scoped-layout".to_owned()]),
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "out-scoped-key",
        "out-scoped-secret-mno",
        Principal {
            key_id: "out-scoped-key".to_owned(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: Some(vec!["wall-1".to_owned()]),
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "cast-save-key",
        "cast-save-secret-pqr",
        Principal {
            key_id: "cast-save-key".to_owned(),
            role: Role::Operator,
            scoped_object_ids: Some(vec![
                "cast-session-savable".to_owned(),
                "dev-savable".to_owned(),
            ]),
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "disco-scoped-key",
        "disco-scoped-secret-stu",
        Principal {
            key_id: "disco-scoped-key".to_owned(),
            role: Role::Operator,
            scoped_object_ids: None,
            scoped_output_ids: None,
            scoped_discovery_domains: Some(vec!["site-a".to_owned()]),
        },
    );
    register_tally_scoped_keys(&mut keys);
    keys
}

/// Register the tally per-object-authz BOLA test keys (split out of
/// [`seeded_keys`] to keep that function under the line-count lint).
///
/// Both keys share the object allowlist `["tile:2", "main-profile",
/// "in-cell"]`: `tally-scoped-key` is a plain `Operator` (for
/// read/write-gated routes), and `tally-scoped-admin-key` is an `Admin` scoped
/// to the SAME allowlist (so `DELETE /tally/profiles/{id}`, which requires
/// `Administer`, can prove the object-authz check rather than just the role
/// gate a plain Operator would also fail on).
fn register_tally_scoped_keys(keys: &mut ApiKeyStore) {
    let allowlist = || {
        vec![
            "tile:2".to_owned(),
            "main-profile".to_owned(),
            "in-cell".to_owned(),
        ]
    };
    keys.register(
        "tally-scoped-key",
        "tally-scoped-secret-yz1",
        Principal {
            key_id: "tally-scoped-key".to_owned(),
            role: Role::Operator,
            scoped_object_ids: Some(allowlist()),
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        },
    );
    keys.register(
        "tally-scoped-admin-key",
        "tally-scoped-admin-secret-yz2",
        Principal {
            key_id: "tally-scoped-admin-key".to_owned(),
            role: Role::Admin,
            scoped_object_ids: Some(allowlist()),
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        },
    );
}

/// Build a fresh harness with a small command-bus capacity (so overflow is
/// testable) and a seeded key store.
pub fn harness() -> Harness {
    harness_with_capacity(4)
}

/// Build a harness whose [`AppState`] is customized before the router is
/// built (e.g. `with_base_document`, `with_working_layout_id`).
pub fn harness_with(customize: impl FnOnce(AppState) -> AppState) -> Harness {
    harness_customized(4, customize)
}

/// Build a harness with a specific command-bus capacity.
pub fn harness_with_capacity(capacity: usize) -> Harness {
    harness_customized(capacity, |state| state)
}

/// Build a harness with a specific command-bus capacity and a state customizer
/// applied before the router is constructed.
pub fn harness_customized(
    capacity: usize,
    customize: impl FnOnce(AppState) -> AppState,
) -> Harness {
    let engine = Arc::new(EnginePublisher::<EngineStateSnapshot, Event>::new(64));
    let (tx, rx) = command_bus(capacity);
    let alarms: Arc<dyn AlarmRepository> = Arc::new(InMemoryAlarmStore::new());
    let warnings: Arc<dyn WarningRepository> = Arc::new(InMemoryWarningStore::new());
    let salvos: Arc<dyn SalvoRepository> = Arc::new(InMemorySalvoStore::new());
    let tally = Arc::new(TallyMirror::new());
    let nmos = Arc::new(NmosRegistry::new());
    let logs = Arc::new(multiview_telemetry::LogRing::new(2000));
    let state = AppState::new(
        Arc::clone(&engine),
        tx,
        Arc::new(InMemoryRepository::new()),
        Arc::new(seeded_keys()),
    )
    .with_alarm_store(Arc::clone(&alarms))
    .with_warning_store(Arc::clone(&warnings))
    .with_salvo_store(Arc::clone(&salvos))
    .with_tally_mirror(Arc::clone(&tally))
    .with_nmos(Arc::clone(&nmos))
    .with_log_ring(Arc::clone(&logs))
    .with_ack_clock(Arc::new(|| MediaTime::from_nanos(ACK_NANOS)));
    let state = customize(state);
    Harness {
        router: multiview_control::router(state),
        engine,
        commands: rx,
        alarms,
        warnings,
        salvos,
        tally,
        nmos,
        logs,
    }
}

/// Send a request through the router, returning the response.
pub async fn send(router: &Router, request: Request<Body>) -> Response<Body> {
    router
        .clone()
        .oneshot(request)
        .await
        .expect("router should produce a response")
}

/// Read the entire response body into bytes.
pub async fn body_bytes(response: Response<Body>) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("body should collect")
        .to_bytes()
        .to_vec()
}

/// Read the response body as parsed JSON.
pub async fn body_json(response: Response<Body>) -> serde_json::Value {
    let bytes = body_bytes(response).await;
    serde_json::from_slice(&bytes).expect("body should be JSON")
}

/// Build a `GET` request with a Bearer token.
pub fn get(path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request should build")
}

/// Build a `POST` request with a Bearer token and JSON body.
pub fn post_json(path: &str, token: &str, body: &serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .expect("request should build")
}

/// Build a `PATCH` request with a Bearer token and JSON body.
pub fn patch_json(path: &str, token: &str, body: &serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("PATCH")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .expect("request should build")
}

/// Read the `ETag` header off a response, if present.
pub fn etag(response: &Response<Body>) -> Option<String> {
    response
        .headers()
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Build a bodyless `POST` request with a Bearer token and an optional
/// `If-Match` header (used for the alarm acknowledge endpoint).
pub fn post_if_match(path: &str, token: &str, if_match: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if let Some(value) = if_match {
        builder = builder.header(header::IF_MATCH, value);
    }
    builder.body(Body::empty()).expect("request should build")
}

/// Build a bodyless `DELETE` request with a Bearer token and optional `If-Match`.
pub fn delete_if_match(path: &str, token: &str, if_match: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("DELETE")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if let Some(value) = if_match {
        builder = builder.header(header::IF_MATCH, value);
    }
    builder.body(Body::empty()).expect("request should build")
}

/// Build a `DELETE` request with a Bearer token and a JSON body.
pub fn delete_json(path: &str, token: &str, body: &serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .expect("request should build")
}

/// Build a `PUT` request with a Bearer token, optional `If-Match`, and JSON body.
pub fn put_json(
    path: &str,
    token: &str,
    if_match: Option<&str>,
    body: &serde_json::Value,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method("PUT")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = if_match {
        builder = builder.header(header::IF_MATCH, value);
    }
    builder
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .expect("request should build")
}
