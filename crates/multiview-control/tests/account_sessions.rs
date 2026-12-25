//! Android connect engine routes (conspect#1070 step 4): redeeming a backend
//! account grant at `/api/v1/account/sessions`, and the `ces1.` session token on
//! WHIP publish, WHEP view and the `MoQ` output lease — confined to exactly the
//! granted object and operations, ended on revoke (every transport closed).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::similar_names
)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey};
use multiview_control::account_grant::{
    AccountGrants, EndReason, GrantTrust, Revoke, DEFAULT_ISSUER, GRANT_PREFIX, GRANT_TYP,
};
use multiview_control::moq::{MoqFence, MoqLease, MoqProvider, MoqRegistry, MoqReject, MoqVideo};
use multiview_control::{
    command_bus, ApiKeyStore, AppState, InMemoryRepository, Principal, Role, WhepOutputAnswer,
    WhepOutputAuth, WhepOutputProvider, WhepOutputReject, WhepScope, WhipAnswer, WhipAuth,
    WhipProvider, WhipReject,
};
use multiview_engine::EnginePublisher;

mod support;
use support::{body_json, send, ADMIN_TOKEN, OPERATOR_TOKEN, PEPPER};

const ENGINE: &str = "mch_engine1";

const OFFER_AV: &str = "v=0\r\no=- 0 0 IN IP6 ::\r\ns=-\r\nt=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 H264/90000\r\na=sendonly\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=sendonly\r\n";
const OFFER_A: &str = "v=0\r\no=- 0 0 IN IP6 ::\r\ns=-\r\nt=0 0\r\n\
m=video 0 UDP/TLS/RTP/SAVPF 96\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=rtpmap:111 opus/48000/2\r\na=sendonly\r\n";

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn grant(obj: &str, ops: &[&str], jti: &str, extra: Option<(&str, &str)>) -> String {
    let now = unix_now();
    let mut body = serde_json::json!({
        "iss": DEFAULT_ISSUER, "aud": format!("conspect-engine:{ENGINE}"),
        "sub": "usr_1", "org": "org_1", "ins": "ins_1", "eng": ENGINE,
        "obj": obj, "ops": ops, "jti": jti,
        "iat": now, "exp": now + 60, "sxp": now + 3600,
    });
    if let Some((k, v)) = extra {
        body[k] = serde_json::Value::String(v.to_owned());
    }
    let h = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&serde_json::json!({"alg":"EdDSA","kid":"k1","typ":GRANT_TYP})).unwrap(),
    );
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&body).unwrap());
    let input = format!("{h}.{p}");
    let sig = key().sign(input.as_bytes());
    format!(
        "{GRANT_PREFIX}{input}.{}",
        URL_SAFE_NO_PAD.encode(sig.to_bytes())
    )
}

#[derive(Default)]
struct FakeWhip {
    sessions: Mutex<Vec<(String, String)>>,
    next: AtomicUsize,
}
impl WhipProvider for FakeWhip {
    fn negotiate(&self, source: &str, _: &str, auth: &WhipAuth) -> Result<WhipAnswer, WhipReject> {
        if !auth.write_key {
            return Err(WhipReject::Forbidden);
        }
        let id = format!("whip-{}", self.next.fetch_add(1, Ordering::SeqCst));
        self.sessions
            .lock()
            .unwrap()
            .push((source.into(), id.clone()));
        Ok(WhipAnswer {
            session_id: id,
            sdp: "v=0\r\n".into(),
        })
    }
    fn is_live(&self, obj: &str, id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .any(|(a, b)| a == obj && b == id)
    }
    fn release(&self, source: &str, id: &str, _: &WhipAuth) -> bool {
        let mut s = self.sessions.lock().unwrap();
        let n = s.len();
        s.retain(|(a, b)| !(a == source && b == id));
        s.len() != n
    }
    fn active_sessions(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }
}

#[derive(Default)]
struct FakeWhep {
    sessions: Mutex<Vec<(String, String)>>,
    next: AtomicUsize,
}
impl WhepOutputProvider for FakeWhep {
    fn negotiate(
        &self,
        output: &str,
        _: &str,
        auth: &WhepOutputAuth,
    ) -> Result<WhepOutputAnswer, WhepOutputReject> {
        if !auth.view_key {
            return Err(WhepOutputReject::Forbidden);
        }
        let id = format!("whep-{}", self.next.fetch_add(1, Ordering::SeqCst));
        self.sessions
            .lock()
            .unwrap()
            .push((output.into(), id.clone()));
        Ok(WhepOutputAnswer {
            session_id: id,
            sdp: "v=0\r\n".into(),
        })
    }
    fn is_live(&self, obj: &str, id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .any(|(a, b)| a == obj && b == id)
    }
    fn release(&self, output: &str, id: &str, _: &WhepOutputAuth) -> bool {
        let mut s = self.sessions.lock().unwrap();
        let n = s.len();
        s.retain(|(a, b)| !(a == output && b == id));
        s.len() != n
    }
    fn active_sessions(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }
}

struct Fence(Arc<AtomicUsize>);
impl MoqFence for Fence {
    fn revoke(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
struct FakeMoq {
    fenced: Arc<AtomicUsize>,
    seen: Mutex<Vec<Principal>>,
}
impl MoqProvider for FakeMoq {
    fn available(&self) -> bool {
        true
    }
    fn admit(
        &self,
        principal: &Principal,
        _: &WhepScope,
        _: &str,
        _: Duration,
    ) -> Result<(MoqLease, Arc<dyn MoqFence>), MoqReject> {
        self.seen.lock().unwrap().push(principal.clone());
        Ok((
            MoqLease {
                lease_id: String::new(),
                generation: 1,
                expires_at: String::new(),
                expires_in_ms: 0,
                url: "https://engine.test".into(),
                broadcast: "media".into(),
                protocol: "moqt-16".into(),
                video: MoqVideo {
                    codec: "vp8".into(),
                    coded_width: 320,
                    coded_height: 180,
                    description: None,
                },
                video_alternatives: vec![],
                clock_wall_micros: None,
                audio: vec![],
            },
            Arc::new(Fence(self.fenced.clone())),
        ))
    }
}

struct World {
    router: axum::Router,
    grants: Arc<AccountGrants>,
    whip: Arc<FakeWhip>,
    whep: Arc<FakeWhep>,
    moq: Arc<FakeMoq>,
}

fn world(enabled: bool) -> World {
    let engine = Arc::new(EnginePublisher::new(64));
    let (tx, _rx) = command_bus(4);
    let mut keys = ApiKeyStore::new(PEPPER.to_vec());
    for (id, secret, role) in [
        ("admin-key", "admin-secret-abc", Role::Admin),
        ("operator-key", "operator-secret-def", Role::Operator),
    ] {
        keys.register(
            id,
            secret,
            Principal {
                key_id: id.into(),
                role,
                scoped_object_ids: None,
                scoped_output_ids: None,
                scoped_discovery_domains: None,
            },
        );
    }
    let grants = Arc::new(if enabled {
        let mut k = HashMap::new();
        k.insert("k1".to_owned(), key().verifying_key());
        AccountGrants::new(GrantTrust {
            issuer: DEFAULT_ISSUER.into(),
            engine_id: ENGINE.into(),
            keys: k,
        })
    } else {
        AccountGrants::disabled()
    });
    let whip = Arc::new(FakeWhip::default());
    let whep = Arc::new(FakeWhep::default());
    let moq = Arc::new(FakeMoq {
        fenced: Arc::default(),
        seen: Mutex::default(),
    });
    let registry = Arc::new(MoqRegistry::new(moq.clone(), Duration::from_secs(30), 8));
    let state = AppState::new(
        engine,
        tx,
        Arc::new(InMemoryRepository::new()),
        Arc::new(keys),
    )
    .with_whip(whip.clone())
    .with_whep_output(whep.clone())
    .with_moq(registry)
    .with_account_grants(grants.clone());
    World {
        router: multiview_control::router(state),
        grants,
        whip,
        whep,
        moq,
    }
}

fn req(method: &str, path: &str, bearer: Option<&str>, sdp: Option<&str>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(t) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    match sdp {
        Some(s) => b
            .header(header::CONTENT_TYPE, "application/sdp")
            .body(Body::from(s.to_owned()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    }
}

async fn open(w: &World, credential: &str) -> (String, String) {
    let res = send(
        &w.router,
        req("POST", "/api/v1/account/sessions", Some(credential), None),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let body = body_json(res).await;
    (
        body["sessionId"].as_str().unwrap().to_owned(),
        body["sessionToken"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn disabled_engine_refuses_grants_503() {
    let w = world(false);
    let g = grant("phone-cam", &["publish_camera"], "grt_1", None);
    let res = send(
        &w.router,
        req("POST", "/api/v1/account/sessions", Some(&g), None),
    )
    .await;
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn redeem_requires_a_grant_and_is_single_use() {
    let w = world(true);
    let none = send(
        &w.router,
        req("POST", "/api/v1/account/sessions", None, None),
    )
    .await;
    assert_eq!(none.status(), StatusCode::UNAUTHORIZED);
    // An API key is not a grant.
    let key = send(
        &w.router,
        req("POST", "/api/v1/account/sessions", Some(ADMIN_TOKEN), None),
    )
    .await;
    assert_eq!(key.status(), StatusCode::UNAUTHORIZED);
    let g = grant("phone-cam", &["publish_camera"], "grt_1", None);
    open(&w, &g).await;
    let replay = send(
        &w.router,
        req("POST", "/api/v1/account/sessions", Some(&g), None),
    )
    .await;
    assert_eq!(replay.status(), StatusCode::FORBIDDEN);
    // A grant signed by another key.
    let forged = {
        let mut parts: Vec<String> = g.split('.').map(str::to_owned).collect();
        parts[3] = URL_SAFE_NO_PAD.encode([0u8; 64]);
        parts.join(".")
    };
    let res = send(
        &w.router,
        req("POST", "/api/v1/account/sessions", Some(&forged), None),
    )
    .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn whip_publish_is_confined_to_the_granted_object_and_tracks() {
    let w = world(true);
    let (_, mic_only) = open(&w, &grant("phone-cam", &["publish_mic"], "grt_m", None)).await;
    // Another object: forbidden, nothing negotiated.
    let other = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whip/studio-cam",
            Some(&mic_only),
            Some(OFFER_A),
        ),
    )
    .await;
    assert_eq!(other.status(), StatusCode::FORBIDDEN);
    // Video with a mic-only grant: forbidden.
    let video = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whip/phone-cam",
            Some(&mic_only),
            Some(OFFER_AV),
        ),
    )
    .await;
    assert_eq!(video.status(), StatusCode::FORBIDDEN);
    assert_eq!(w.whip.active_sessions(), 0);
    let ok = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whip/phone-cam",
            Some(&mic_only),
            Some(OFFER_A),
        ),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::CREATED);
    assert_eq!(w.whip.active_sessions(), 1);
    // A play session cannot publish.
    let (_, play) = open(
        &w,
        &grant(
            "return-1",
            &["play_return"],
            "grt_p",
            Some(("pub", "programme")),
        ),
    )
    .await;
    let res = send(
        &w.router,
        req("POST", "/api/v1/whip/return-1", Some(&play), Some(OFFER_A)),
    )
    .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn revoke_closes_the_live_publish_and_later_use_is_410() {
    let w = world(true);
    let (_, token) = open(
        &w,
        &grant(
            "phone-cam",
            &["publish_camera", "publish_mic"],
            "grt_r",
            None,
        ),
    )
    .await;
    let ok = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whip/phone-cam",
            Some(&token),
            Some(OFFER_AV),
        ),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::CREATED);
    assert_eq!(w.whip.active_sessions(), 1);
    assert_eq!(
        w.grants
            .revoke_grants(
                &[Revoke {
                    grant_id: "grt_r".to_owned(),
                    reason: EndReason::MemberRemoved,
                }],
                SystemTime::now()
            )
            .map(|o| o.ended),
        Ok(1)
    );
    assert_eq!(w.whip.active_sessions(), 0, "revoke tears the publish down");
    let after = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whip/phone-cam",
            Some(&token),
            Some(OFFER_AV),
        ),
    )
    .await;
    assert_eq!(after.status(), StatusCode::GONE);
}

#[tokio::test]
async fn whep_and_moq_play_only_the_granted_return_and_switching_closes_the_other() {
    let w = world(true);
    let (_, token) = open(
        &w,
        &grant(
            "return-1",
            &["play_return"],
            "grt_w",
            Some(("pub", "programme")),
        ),
    )
    .await;
    let other = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whep/return-2",
            Some(&token),
            Some(OFFER_AV),
        ),
    )
    .await;
    assert_eq!(other.status(), StatusCode::FORBIDDEN);
    let whep = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whep/return-1",
            Some(&token),
            Some(OFFER_AV),
        ),
    )
    .await;
    assert_eq!(whep.status(), StatusCode::CREATED);
    assert_eq!(w.whep.active_sessions(), 1);

    let bad = send(
        &w.router,
        req(
            "POST",
            "/api/v1/preview/outputs/return-2/moq",
            Some(&token),
            None,
        ),
    )
    .await;
    assert_eq!(bad.status(), StatusCode::FORBIDDEN);
    let lease = send(
        &w.router,
        req(
            "POST",
            "/api/v1/preview/outputs/return-1/moq",
            Some(&token),
            None,
        ),
    )
    .await;
    assert_eq!(lease.status(), StatusCode::CREATED);
    // Switching to MoQ closes the WebRTC leg.
    assert_eq!(w.whep.active_sessions(), 0);
    // The lease ran under a principal confined to that one output.
    let seen = w.moq.seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(seen.scoped_output_ids, Some(vec!["return-1".to_owned()]));
    assert_eq!(seen.role, Role::Operator);
    // Revoke fences the lease.
    w.grants
        .revoke_grants(
            &[Revoke {
                grant_id: "grt_w".to_owned(),
                reason: EndReason::MemberRemoved,
            }],
            SystemTime::now(),
        )
        .expect("revoke persists");
    assert_eq!(w.moq.fenced.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn session_list_is_admin_and_delete_is_own_token_or_admin() {
    let w = world(true);
    // Two different objects: a second publish grant for the SAME object takes the
    // first session over (draft 3), so two concurrent sessions need two objects.
    let (id, token) = open(&w, &grant("phone-cam", &["publish_mic"], "grt_d", None)).await;
    let (id2, _t2) = open(&w, &grant("phone-cam-2", &["publish_mic"], "grt_e", None)).await;
    let op = send(
        &w.router,
        req(
            "GET",
            "/api/v1/account/sessions",
            Some(OPERATOR_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(op.status(), StatusCode::FORBIDDEN);
    let list = send(
        &w.router,
        req("GET", "/api/v1/account/sessions", Some(ADMIN_TOKEN), None),
    )
    .await;
    assert_eq!(list.status(), StatusCode::OK);
    let text = body_json(list).await.to_string();
    assert!(
        text.contains(&id) && !text.contains("ces1."),
        "lists ids, never tokens"
    );
    // One session's token cannot end another session.
    let cross = send(
        &w.router,
        req(
            "DELETE",
            &format!("/api/v1/account/sessions/{id2}"),
            Some(&token),
            None,
        ),
    )
    .await;
    // Not this token's session: 401 (no oracle), and the other session lives on.
    assert_eq!(cross.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(w.grants.session_count(), 2);
    let own = send(
        &w.router,
        req(
            "DELETE",
            &format!("/api/v1/account/sessions/{id}"),
            Some(&token),
            None,
        ),
    )
    .await;
    assert_eq!(own.status(), StatusCode::NO_CONTENT);
    let operator = send(
        &w.router,
        req(
            "DELETE",
            &format!("/api/v1/account/sessions/{id2}"),
            Some(OPERATOR_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(operator.status(), StatusCode::FORBIDDEN);
    let admin = send(
        &w.router,
        req(
            "DELETE",
            &format!("/api/v1/account/sessions/{id2}"),
            Some(ADMIN_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(admin.status(), StatusCode::NO_CONTENT);
    let gone = send(
        &w.router,
        req(
            "DELETE",
            &format!("/api/v1/account/sessions/{id2}"),
            Some(ADMIN_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_second_publish_grant_for_the_object_takes_the_session_over() {
    let w = world(true);
    let (_id, first) = open(&w, &grant("phone-cam", &["publish_mic"], "grt_t1", None)).await;
    let _second = open(&w, &grant("phone-cam", &["publish_mic"], "grt_t2", None)).await;
    assert_eq!(w.grants.session_count(), 1);
    // The first session's token now answers 410 with the reason.
    let res = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whip/phone-cam",
            Some(&first),
            Some(OFFER_AV),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::GONE);
    assert!(body_json(res).await.to_string().contains("taken-over"));
}

/// Review finding 2: a `ces1.` play session deletes its own WHEP viewer (and
/// only its own), and a leg that died on its own (here: the transport dropped
/// it) is noticed by the sweep, exactly once, starting the redial grace.
#[tokio::test]
async fn whep_delete_with_the_session_token_and_dead_legs_detach_once() {
    let w = world(true);
    let (sid, token) = open(
        &w,
        &grant(
            "return-1",
            &["play_return"],
            "grt_d",
            Some(("pub", "programme")),
        ),
    )
    .await;
    let whep = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whep/return-1",
            Some(&token),
            Some(OFFER_AV),
        ),
    )
    .await;
    assert_eq!(whep.status(), StatusCode::CREATED);
    let location = whep.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(w.grants.sessions()[0].connected);
    // Another viewer's id (not this session's leg) is a 404, untouched.
    let foreign = send(
        &w.router,
        req(
            "DELETE",
            "/api/v1/whep/return-1/sessions/whep-99",
            Some(&token),
            None,
        ),
    )
    .await;
    assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
    let gone = send(&w.router, req("DELETE", &location, Some(&token), None)).await;
    assert_eq!(gone.status(), StatusCode::OK);
    assert_eq!(w.whep.active_sessions(), 0);
    assert!(!w.grants.sessions()[0].connected, "detached: grace started");
    let again = send(&w.router, req("DELETE", &location, Some(&token), None)).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND, "exactly once");

    // A leg the transport dropped on its own (ICE death / idle reap).
    let whep = send(
        &w.router,
        req(
            "POST",
            "/api/v1/whep/return-1",
            Some(&token),
            Some(OFFER_AV),
        ),
    )
    .await;
    assert_eq!(whep.status(), StatusCode::CREATED);
    assert!(w.grants.sessions()[0].connected);
    w.whep.sessions.lock().unwrap().clear();
    assert_eq!(w.grants.sweep(SystemTime::now()), 0);
    assert!(!w.grants.sessions()[0].connected);
    assert_eq!(w.grants.sessions()[0].session_id, sid);

    // MoQ: the session token releases its own lease, once.
    let lease = send(
        &w.router,
        req(
            "POST",
            "/api/v1/preview/outputs/return-1/moq",
            Some(&token),
            None,
        ),
    )
    .await;
    assert_eq!(lease.status(), StatusCode::CREATED);
    let body = body_json(lease).await;
    let path = format!(
        "/api/v1/preview/outputs/return-1/moq/{}?generation={}",
        body["lease_id"].as_str().unwrap(),
        body["generation"]
    );
    assert!(w.grants.sessions()[0].connected);
    let released = send(&w.router, req("DELETE", &path, Some(&token), None)).await;
    assert_eq!(released.status(), StatusCode::OK);
    assert_eq!(w.moq.fenced.load(Ordering::SeqCst), 1);
    assert!(!w.grants.sessions()[0].connected);
}

/// Decisions D1/D3: the operator sees the store's restore source, the clock
/// skew and the refresh state (Admin only).
#[tokio::test]
async fn account_status_is_admin_and_reports_store_and_clock() {
    let w = world(true);
    let denied = send(
        &w.router,
        req("GET", "/api/v1/account/status", Some(OPERATOR_TOKEN), None),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let now = SystemTime::now();
    w.grants
        .note_backend_time(now - Duration::from_secs(40), now);
    let ok = send(
        &w.router,
        req("GET", "/api/v1/account/status", Some(ADMIN_TOKEN), None),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
    let body = body_json(ok).await;
    assert_eq!(body["enabled"], true);
    assert_eq!(body["store"]["restoredFrom"], "memory");
    assert_eq!(body["clockSkew"]["seconds"], 40);
    assert_eq!(body["clockSkew"]["warning"], true);
}

/// Read a tally SSE body until `until` holds, the stream ends (`true`), or
/// the deadline passes (`false`).
async fn read_sse(body: &mut Body, text: &mut String, until: impl Fn(&str) -> bool) -> bool {
    use http_body_util::BodyExt as _;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while !until(text) {
        let Ok(frame) = tokio::time::timeout_at(deadline, body.frame()).await else {
            return false;
        };
        match frame {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    text.push_str(&String::from_utf8_lossy(data));
                }
            }
            _ => return true,
        }
    }
    true
}

/// The stream has closed: no frame other than end of body follows.
async fn closed(body: &mut Body) -> bool {
    use http_body_util::BodyExt as _;
    matches!(
        tokio::time::timeout(Duration::from_secs(8), body.frame()).await,
        Ok(None)
    )
}

fn tally(path: &str, token: &str) -> Request<Body> {
    let mut r = req("GET", path, Some(token), None);
    r.headers_mut()
        .insert(header::ACCEPT, "text/event-stream".parse().unwrap());
    r
}

/// Source tally (#1070): a `ces1.` publish session reads the tally of exactly
/// the object it publishes; another source and a play session are 403.
#[tokio::test]
async fn a_session_reads_tally_only_for_the_object_it_publishes() {
    let w = world(true);
    let (_, publish) = open(&w, &grant("phone-cam", &["publish_camera"], "grt_p", None)).await;
    let (_, mic) = open(&w, &grant("phone-mic", &["publish_mic"], "grt_m", None)).await;
    let (_, play) = open(
        &w,
        &grant("ret1", &["play_return"], "grt_v", Some(("ins", "ins_2"))),
    )
    .await;
    for (path, token, want) in [
        ("/api/v1/sources/phone-cam/tally", &publish, StatusCode::OK),
        ("/api/v1/sources/phone-mic/tally", &mic, StatusCode::OK),
        (
            "/api/v1/sources/cam1/tally",
            &publish,
            StatusCode::FORBIDDEN,
        ),
        (
            "/api/v1/sources/phone-mic/tally",
            &publish,
            StatusCode::FORBIDDEN,
        ),
        ("/api/v1/sources/ret1/tally", &play, StatusCode::FORBIDDEN),
        (
            "/api/v1/sources/phone-cam/tally",
            &play,
            StatusCode::FORBIDDEN,
        ),
    ] {
        let res = send(&w.router, tally(path, token)).await;
        assert_eq!(res.status(), want, "{path}");
    }
    let guessed = format!("ces1.{}", "A".repeat(43));
    let res = send(
        &w.router,
        tally("/api/v1/sources/phone-cam/tally", &guessed),
    )
    .await;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

/// An open tally stream ends when its session ends, with that exact reason,
/// and closes; a later open is 410 with the same reason.
#[tokio::test]
async fn a_tally_stream_ends_with_its_session_and_the_exact_reason() {
    let w = world(true);
    for (jti, reason, slug) in [
        ("grt_e1", EndReason::OperatorEnded, "operator-ended"),
        ("grt_e2", EndReason::MemberRemoved, "member-removed"),
    ] {
        let (id, token) = open(&w, &grant("phone-cam", &["publish_camera"], jti, None)).await;
        let res = send(&w.router, tally("/api/v1/sources/phone-cam/tally", &token)).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        let mut text = String::new();
        assert!(read_sse(&mut body, &mut text, |t| t.contains("event: tally")).await);
        if reason == EndReason::OperatorEnded {
            assert!(w.grants.end_session_with(&id, reason, SystemTime::now()));
        } else {
            w.grants
                .revoke_grants(
                    &[Revoke {
                        grant_id: jti.to_owned(),
                        reason,
                    }],
                    SystemTime::now(),
                )
                .unwrap();
        }
        assert!(read_sse(&mut body, &mut text, |t| t.contains("event: ended")).await);
        assert!(
            text.contains(&format!(r#"{{"reason":"{slug}"}}"#)),
            "{text}"
        );
        assert!(closed(&mut body).await, "the stream closes after ended");
        let res = send(&w.router, tally("/api/v1/sources/phone-cam/tally", &token)).await;
        assert_eq!(res.status(), StatusCode::GONE);
        assert!(body_json(res).await.to_string().contains(slug));
    }
}

/// A session revoked by another member, or taken over by a newer grant for
/// the object, gets `ended` with that reason and no further events.
#[tokio::test]
async fn a_revoked_or_taken_over_session_gets_no_further_tally_events() {
    let w = world(true);
    let (_, first) = open(&w, &grant("phone-cam", &["publish_camera"], "grt_a", None)).await;
    let res = send(&w.router, tally("/api/v1/sources/phone-cam/tally", &first)).await;
    let mut body = res.into_body();
    let mut text = String::new();
    assert!(read_sse(&mut body, &mut text, |t| t.contains("event: tally")).await);
    let (_, second) = open(&w, &grant("phone-cam", &["publish_camera"], "grt_b", None)).await;
    assert!(read_sse(&mut body, &mut text, |t| t.contains("event: ended")).await);
    assert!(text.contains(r#"{"reason":"taken-over"}"#), "{text}");
    assert!(closed(&mut body).await, "no events after taken-over");

    let res = send(&w.router, tally("/api/v1/sources/phone-cam/tally", &second)).await;
    let mut body = res.into_body();
    let mut text = String::new();
    assert!(read_sse(&mut body, &mut text, |t| t.contains("event: tally")).await);
    w.grants
        .revoke_grants(
            &[Revoke {
                grant_id: "grt_b".to_owned(),
                reason: EndReason::from_backend("explicit-other"),
            }],
            SystemTime::now(),
        )
        .unwrap();
    assert!(read_sse(&mut body, &mut text, |t| t.contains("event: ended")).await);
    assert!(text.contains(r#"{"reason":"revoked"}"#), "{text}");
    assert!(closed(&mut body).await, "no events after revoked");
}
