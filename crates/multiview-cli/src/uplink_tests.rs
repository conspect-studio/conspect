//! Uplink client: frame handling, acknowledgement, backoff, URLs and the socket loop
//! against a local fake backend.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey};
use multiview_control::account_grant::{
    AccountReject, GrantTrust, DEFAULT_ISSUER, GRANT_PREFIX, GRANT_TYP,
};
use std::collections::HashMap;
use std::sync::Mutex;

const ENGINE: &str = "mch_engine1";

fn unix() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[1; 32])
}

fn trust() -> GrantTrust {
    let mut keys = HashMap::new();
    keys.insert("k1".to_owned(), key().verifying_key());
    GrantTrust {
        issuer: DEFAULT_ISSUER.to_owned(),
        engine_id: ENGINE.to_owned(),
        keys,
    }
}

fn grant(jti: &str, obj: &str) -> String {
    let now = unix();
    let body = serde_json::json!({
        "iss": DEFAULT_ISSUER, "aud": format!("conspect-engine:{ENGINE}"),
        "sub": "usr_1", "org": "org_1", "ins": "ins_1", "eng": ENGINE,
        "obj": obj, "ops": ["publish_mic"], "jti": jti,
        "iat": now, "exp": now + 60, "sxp": now + 3600,
    });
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

fn page(ids: &[&str], final_: bool, reasons: Option<Value>) -> String {
    let mut v = serde_json::json!({
        "type": "grant-revoke", "syncId": "s1", "seq": 0, "grantIds": ids, "final": final_,
    });
    if let Some(r) = reasons {
        v["reasons"] = r;
    }
    v.to_string()
}

fn sends(replies: &[Reply]) -> Vec<Value> {
    replies
        .iter()
        .filter_map(|r| match r {
            Reply::Send(s) => Some(serde_json::from_str(s).unwrap()),
            Reply::None => None,
        })
        .collect()
}

#[test]
fn a_revoke_page_ends_the_session_with_the_backend_reason_and_acks_after_applying() {
    let g = AccountGrants::new(trust());
    let opened = g
        .redeem(&grant("grt_a", "cam-a"), SystemTime::now())
        .unwrap();
    let ended = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&ended);
    assert!(g.bind_session(
        &opened.session_id,
        multiview_control::account_grant::SessionTransport::WebRtc,
        Box::new(move |r| *seen.lock().unwrap() = Some(r)),
    ));
    let replies = handle_frame(
        &g,
        &page(
            &["grt_a"],
            true,
            Some(serde_json::json!({"grt_a": "membership-ended"})),
        ),
        SystemTime::now(),
    );
    assert_eq!(
        sends(&replies),
        vec![serde_json::json!({"type": "grant-revoke-ack", "grantIds": ["grt_a"]})]
    );
    assert_eq!(g.session_count(), 0);
    assert_eq!(*ended.lock().unwrap(), Some(EndReason::MemberRemoved));
    assert_eq!(
        g.authorize_publish(&opened.session_token, "cam-a", SystemTime::now())
            .err(),
        Some(AccountReject::Ended(EndReason::MemberRemoved))
    );
}

#[test]
fn only_a_final_page_opens_redeeming_after_a_reconnect() {
    let g = AccountGrants::new(trust());
    g.uplink_connecting();
    let _ = handle_frame(&g, &page(&["grt_x"], false, None), SystemTime::now());
    assert_eq!(
        g.redeem(&grant("grt_b", "cam-b"), SystemTime::now()).err(),
        Some(AccountReject::Unavailable)
    );
    let replies = handle_frame(&g, &page(&[], true, None), SystemTime::now());
    // An empty final page needs no ack, but it completes the sync.
    assert_eq!(sends(&replies), Vec::<Value>::new());
    assert!(g
        .redeem(&grant("grt_b", "cam-b"), SystemTime::now())
        .is_ok());
}

#[test]
fn a_revoke_the_store_cannot_persist_is_not_acknowledged_and_does_not_complete_the_sync() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grants.json");
    let g = AccountGrants::persistent(trust(), path).unwrap();
    // Make the directory unwritable: the store cannot persist the revoke.
    drop(dir);
    let replies = handle_frame(&g, &page(&["grt_c"], true, None), SystemTime::now());
    assert_eq!(
        sends(&replies),
        Vec::<Value>::new(),
        "never ack what was not persisted"
    );
    assert_eq!(
        g.redeem(&grant("grt_d", "cam-d"), SystemTime::now()).err(),
        Some(AccountReject::Unavailable),
        "the sync is not complete"
    );
}

#[test]
fn acks_are_chunked_at_200_ids() {
    let g = AccountGrants::new(trust());
    let ids: Vec<String> = (0..250).map(|i| format!("grt_{i:04}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let out = sends(&handle_frame(
        &g,
        &page(&refs, false, None),
        SystemTime::now(),
    ));
    let sizes: Vec<usize> = out
        .iter()
        .map(|v| v["grantIds"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, vec![200, 50]);
}

#[test]
fn other_frames_and_oversized_or_malformed_frames_are_ignored() {
    let g = AccountGrants::new(trust());
    for text in [
        r#"{"type":"command","envelope":{}}"#.to_owned(),
        "not json".to_owned(),
        r#"{"type":"grant-revoke","grantIds":"x"}"#.to_owned(),
        format!(
            r#"{{"type":"grant-revoke","grantIds":[],"final":true,"pad":"{}"}}"#,
            "x".repeat(MAX_FRAME)
        ),
    ] {
        assert_eq!(
            handle_frame(&g, &text, SystemTime::now()),
            Vec::<Reply>::new()
        );
    }
}

#[test]
fn backoff_is_bounded_never_zero_and_grows() {
    for attempt in 0..40 {
        for j in [0.0, 0.5, 1.0] {
            let d = backoff(attempt, j);
            assert!(
                d >= BACKOFF_MIN / 2 && d <= BACKOFF_MAX,
                "{attempt} {j} {d:?}"
            );
        }
    }
    assert!(backoff(5, 1.0) > backoff(0, 1.0));
    assert_eq!(backoff(30, 1.0), BACKOFF_MAX);
}

#[test]
fn urls_encode_ids_and_the_reauth_target_is_device_scoped() {
    let s = UplinkSettings {
        api_base: "https://api.example/v0".to_owned(),
        org_id: "org 1".to_owned(),
        device_id: "mch_1".to_owned(),
        binding_id: "bnd_1".to_owned(),
    };
    assert_eq!(
        s.challenge_url(),
        "https://api.example/v0/devices/mch_1/link/challenge?orgId=org%201"
    );
    assert_eq!(
        s.link_url("ab12"),
        "https://api.example/v0/devices/mch_1/link?orgId=org%201&nonce=ab12"
    );
    assert_eq!(
        ws_url(&s.link_url("n")),
        "wss://api.example/v0/devices/mch_1/link?orgId=org%201&nonce=n"
    );
    assert_eq!(s.reauth_htu(), "conspect:device-reauth:mch_1");
    assert!(!format!("{s:?}").contains("bnd_1"));
}

#[test]
fn the_capabilities_frame_matches_the_backend_parser_shape() {
    let caps = Capabilities {
        publish_objects: vec![PublishObject {
            id: "phone-cam".to_owned(),
            kinds: vec!["camera".to_owned(), "mic".to_owned()],
        }],
        return_outputs: vec![ReturnOutput {
            id: "return-a".to_owned(),
            excludes: vec!["phone-cam".to_owned()],
        }],
        public_base_url: Some("https://engine.example".to_owned()),
        moq: true,
        webrtc: true,
        grant_key_ids: vec!["k1".to_owned()],
    };
    let v: Value = serde_json::from_str(&caps.frame()).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "type": "capabilities",
            "publishObjects": [{"id": "phone-cam", "kinds": ["camera", "mic"]}],
            "returnOutputs": [{"id": "return-a", "excludes": ["phone-cam"]}],
            "publicBaseUrl": "https://engine.example",
            "moq": true, "webrtc": true, "grantKeyIds": ["k1"],
        })
    );
}

struct FixedChallenger;

impl Challenger for FixedChallenger {
    fn challenge(
        &self,
        _url: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Challenge, String>> + Send + '_>>
    {
        Box::pin(async {
            Ok(Challenge {
                nonce: "00112233445566778899aabbccddeeff".repeat(2),
                server_date: None,
            })
        })
    }
}

struct TestSigner(SigningKey);

impl DeviceSigner for TestSigner {
    fn public_key_raw(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }
    fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign(message).to_bytes()
    }
}

type Backend = (
    std::net::SocketAddr,
    tokio::sync::mpsc::Receiver<String>,
    tokio::sync::oneshot::Receiver<Option<i64>>,
);

/// A fake backend hub on `[::1]`: records the proof header and every text frame,
/// and sends one final revoke page after the first frame.
async fn fake_backend() -> Backend {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (seen_tx, seen_rx) = tokio::sync::mpsc::channel::<String>(16);
    let (pop_tx, pop_rx) = tokio::sync::oneshot::channel::<Option<i64>>();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut pop_tx = Some(pop_tx);
        let cb =
            |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
             res: tokio_tungstenite::tungstenite::handshake::server::Response| {
                // Verify as the Worker does: the proof over GET, the URL the
                // server sees (`http://<Host><path?query>`), the empty body, the
                // binding id and the nonce from the query.
                let header = |name: &str| {
                    req.headers()
                        .get(name)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned)
                };
                let host = header("host").unwrap_or_default();
                let htu = format!("http://{host}{}", req.uri());
                let nonce = req
                    .uri()
                    .query()
                    .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("nonce=")))
                    .unwrap_or_default()
                    .to_owned();
                let pop = header("Conspect-Device-PoP").and_then(|proof| {
                    multiview_licence::device_pop::testing::verify_pop_header(
                        &TestSigner(SigningKey::from_bytes(&[7; 32])).public_key_raw(),
                        &proof,
                        &multiview_licence::device_pop::testing::PopRequest {
                            htm: req.method().as_str(),
                            htu: &htu,
                            body: b"",
                            instance_id: "bnd_1",
                            nonce_hex: &nonce,
                        },
                    )
                });
                if let Some(tx) = pop_tx.take() {
                    let _ = tx.send(pop);
                }
                Ok(res)
            };
        let mut ws = tokio_tungstenite::accept_hdr_async(tcp, cb).await.unwrap();
        // First frame must be capabilities.
        let first = ws
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .to_string();
        seen_tx.send(first).await.unwrap();
        ws.send(Message::text(page(
            &["grt_live"],
            true,
            Some(serde_json::json!({"grt_live": "engine-unbound"})),
        )))
        .await
        .unwrap();
        while let Some(Ok(m)) = ws.next().await {
            if let Message::Text(t) = m {
                seen_tx.send(t.to_string()).await.unwrap();
            }
        }
    });

    (addr, seen_rx, pop_rx)
}

/// The socket loop against a fake backend: the engine sends capabilities first with
/// its device proof on the upgrade, applies a revoke page, acks it only after, and
/// opens redeeming on the final page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_loop_reports_capabilities_then_applies_and_acks_the_revoke_sync() {
    let (addr, mut seen_rx, pop_rx) = fake_backend().await;
    let grants = Arc::new(AccountGrants::new(trust()));
    let opened = grants
        .redeem(&grant("grt_live", "cam-live"), SystemTime::now())
        .unwrap();
    let uplink = Uplink {
        settings: UplinkSettings {
            api_base: format!("http://[::1]:{}/v0", addr.port()),
            org_id: "org_1".to_owned(),
            device_id: ENGINE.to_owned(),
            binding_id: "bnd_1".to_owned(),
        },
        signer: Arc::new(TestSigner(SigningKey::from_bytes(&[7; 32]))),
        grants: Arc::clone(&grants),
        capabilities: Arc::new(|| Capabilities {
            publish_objects: vec![],
            return_outputs: vec![],
            public_base_url: None,
            moq: false,
            webrtc: true,
            grant_key_ids: vec!["k1".to_owned()],
        }),
        challenger: Arc::new(FixedChallenger),
    };
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(uplink.run(stop_rx));

    let pop = tokio::time::timeout(Duration::from_secs(10), pop_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        pop.is_some(),
        "the upgrade carries a device proof the backend's verifier accepts"
    );
    let first: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(10), seen_rx.recv())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["type"], "capabilities");
    let ack: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(10), seen_rx.recv())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        ack,
        serde_json::json!({"type": "grant-revoke-ack", "grantIds": ["grt_live"]})
    );
    // Applied before the ack: the session is ended with the backend's reason.
    assert_eq!(
        grants
            .authorize_publish(&opened.session_token, "cam-live", SystemTime::now())
            .err(),
        Some(AccountReject::Ended(EndReason::EngineUnlinked))
    );
    // The final page opened redeeming.
    assert!(grants
        .redeem(&grant("grt_next", "cam-next"), SystemTime::now())
        .is_ok());
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap();
}

/// The production challenger is built and used inside the engine's tokio runtime
/// (regression: a blocking client built on a runtime thread panicked at start).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_http_challenger_works_inside_the_runtime() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = tcp.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(
            head.starts_with("GET /v0/devices/mch_1/link/challenge?orgId=org_1 "),
            "{head}"
        );
        let body = r#"{"nonce":"abc123","expiresAtMs":1}"#;
        let res = format!(
            "HTTP/1.1 200 OK\r\ndate: Sun, 06 Nov 1994 08:49:37 GMT\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        tcp.write_all(res.as_bytes()).await.unwrap();
    });
    let challenger = HttpChallenger::new(Transport::PlainLoopback).unwrap();
    let challenge = challenger
        .challenge(format!(
            "http://[::1]:{port}/v0/devices/mch_1/link/challenge?orgId=org_1"
        ))
        .await
        .unwrap();
    assert_eq!(challenge.nonce, "abc123");
    // Decision D3: the backend's clock comes with it.
    assert_eq!(
        challenge.server_date,
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777))
    );
}

/// The default configuration: without `MULTIVIEW_ACCOUNT_GRANT_KEYS` nothing is
/// installed: no uplink or sweep task (so no network call), no session file is
/// read or written, grants stay disabled (redeem answers 503) and nothing is
/// logged (the function returns before any other env read or log line).
#[test]
fn the_default_configuration_installs_nothing() {
    assert!(
        std::env::var_os(GRANT_KEYS_ENV).is_none(),
        "test precondition: {GRANT_KEYS_ENV} is unset in the test environment"
    );
    let publisher = Arc::new(multiview_engine::EnginePublisher::<
        multiview_control::EngineStateSnapshot,
        multiview_events::Event,
    >::new(8));
    let (commands, _rx) = multiview_control::command_bus(8);
    let state = multiview_control::AppState::new(
        publisher,
        commands,
        Arc::new(multiview_control::InMemoryRepository::new()),
        Arc::new(multiview_control::auth::ApiKeyStore::new(b"p".to_vec())),
    );
    let (state, running) = install(
        state,
        &multiview_config::MultiviewConfig::load_from_toml(include_str!(
            "../../../examples/2x2.toml"
        ))
        .unwrap(),
    );
    assert!(running.is_none(), "no task is spawned");
    assert!(!state.account_grants.enabled(), "grants stay disabled");
}

/// Review finding 4: the proof and the revoke sync travel only over TLS. A
/// plaintext base is refused unless it names a loopback host (tests, local
/// development against `wrangler dev`); the WebSocket follows the same rule.
#[test]
fn the_api_base_must_be_https_except_on_loopback() {
    for ok in [
        "https://api.conspect.studio/v0",
        "https://[2001:db8::1]:8443/v0",
    ] {
        assert_eq!(api_transport(ok), Ok(Transport::Tls), "{ok}");
    }
    for loopback in [
        "http://[::1]:8787/v0",
        "http://127.0.0.1:8787/v0",
        "http://localhost:8787/v0",
    ] {
        assert_eq!(
            api_transport(loopback),
            Ok(Transport::PlainLoopback),
            "{loopback}"
        );
    }
    for bad in [
        "http://api.conspect.studio/v0",
        "http://[2001:db8::1]/v0",
        "http://10.0.0.1/v0",
        "ws://api.conspect.studio/v0",
        "ftp://api.conspect.studio/v0",
        "api.conspect.studio/v0",
        "",
    ] {
        assert!(api_transport(bad).is_err(), "{bad}");
    }
    assert_eq!(
        ws_url("https://api.example/v0/devices/m/link?x=1"),
        "wss://api.example/v0/devices/m/link?x=1"
    );
}

/// The production challenger refuses plaintext unless built for a loopback base:
/// reqwest's `https_only` rejects the URL before any connection (a listener
/// that would accept is never reached).
#[tokio::test]
async fn the_challenger_is_https_only_unless_loopback() {
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let tls = HttpChallenger::new(Transport::Tls).unwrap();
    let err = tls
        .challenge(format!(
            "http://[::1]:{port}/v0/devices/m/link/challenge?orgId=o"
        ))
        .await
        .unwrap_err();
    assert_eq!(err, "builder error", "refused before connecting");
    let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
    assert!(accepted.is_err(), "no connection was attempted");
}

/// Review finding 3: an id the store could not keep is not acknowledged (the
/// backend resends it); the stored ones are.
#[test]
fn only_stored_revokes_are_acknowledged() {
    let grants = AccountGrants::new(trust());
    let fill: Vec<String> = (0..multiview_control::account_grant::MAX_REMEMBERED)
        .map(|i| format!("grt_f{i}"))
        .collect();
    for chunk in fill.chunks(400) {
        let ids: Vec<&str> = chunk.iter().map(String::as_str).collect();
        let _ = handle_frame(&grants, &page(&ids, false, None), SystemTime::now());
    }
    let out = handle_frame(
        &grants,
        &page(&["grt_f0", "grt_new"], true, None),
        SystemTime::now(),
    );
    assert_eq!(
        out,
        vec![Reply::Send(
            serde_json::json!({"type": "grant-revoke-ack", "grantIds": ["grt_f0"]}).to_string()
        )]
    );
    // A page with an unstored id does not complete the sync: the engine is not
    // shown as refreshed until the backend's resend is stored.
    assert!(!grants.authorisation_refreshed(SystemTime::now()));
}

/// Decision D3: each challenge's `Date` is compared with the engine clock and
/// recorded on the grant store (shown on GET /api/v1/account/status).
#[tokio::test]
async fn the_challenge_date_is_recorded_as_clock_skew() {
    let grants = Arc::new(AccountGrants::new(trust()));
    let server = SystemTime::now() - Duration::from_secs(90);
    note_challenge_time(&grants, Some(server));
    let skew = grants.clock_skew().unwrap();
    assert!(skew.warning);
    assert!((89..=92).contains(&skew.seconds), "{skew:?}");
    note_challenge_time(&grants, None);
    assert_eq!(grants.clock_skew(), Some(skew), "no Date: unchanged");
}

/// Decision D4: a second process on the same licence directory is detected
/// (an advisory lock) and does not open the shared session store.
#[test]
fn a_second_owner_of_the_licence_directory_is_detected() {
    let dir = tempfile::tempdir().unwrap();
    let first = DirLock::acquire(dir.path()).unwrap();
    let second = DirLock::acquire(dir.path()).unwrap_err();
    assert!(second.contains("another engine process"), "{second}");
    drop(first);
    assert!(DirLock::acquire(dir.path()).is_ok(), "released on drop");
}

/// Decision D2: the uplink does not need the licensing loop. Its own
/// variables win; each falls back to the licensing one, so every existing
/// configuration is read exactly as before. The licensing root key and API
/// token (which the uplink never uses) are not required.
#[test]
fn uplink_settings_are_independent_of_the_licensing_loop() {
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    };
    // Today's configuration: licensing variables only.
    let licensing = env(&[
        ("MULTIVIEW_LICENCE_ORG", "org_1"),
        ("MULTIVIEW_LICENCE_API", "https://api.example/v0/"),
        ("MULTIVIEW_LICENCE_MACHINE_ID", "mch_1"),
        ("MULTIVIEW_LICENCE_BINDING_ID", "bnd_1"),
        ("MULTIVIEW_LICENCE_ROOT", "root"),
        ("MULTIVIEW_LICENCE_TOKEN", "secret"),
    ]);
    let s = uplink_settings_from(&licensing).unwrap();
    assert_eq!(
        (
            s.api_base.as_str(),
            s.org_id.as_str(),
            s.device_id.as_str(),
            s.binding_id.as_str()
        ),
        ("https://api.example/v0", "org_1", "mch_1", "bnd_1")
    );
    // Uplink-only: no root key, no token, no licensing loop.
    let own = env(&[
        ("MULTIVIEW_UPLINK_ORG", "org_2"),
        ("MULTIVIEW_UPLINK_API", "https://api.example/v1"),
        ("MULTIVIEW_UPLINK_BINDING_ID", "bnd_2"),
        ("MULTIVIEW_LICENCE_MACHINE_ID", "mch_2"),
        ("MULTIVIEW_LICENCE_ORG", "org_1"),
    ]);
    let s = uplink_settings_from(&own).unwrap();
    assert_eq!(
        (
            s.api_base.as_str(),
            s.org_id.as_str(),
            s.device_id.as_str(),
            s.binding_id.as_str()
        ),
        ("https://api.example/v1", "org_2", "mch_2", "bnd_2")
    );
    assert_eq!(engine_id_from(&own).as_deref(), Some("mch_2"));
    // Missing a binding: no uplink.
    let partial = env(&[
        ("MULTIVIEW_UPLINK_ORG", "org_2"),
        ("MULTIVIEW_UPLINK_API", "https://api.example/v1"),
        ("MULTIVIEW_LICENCE_MACHINE_ID", "mch_2"),
    ]);
    assert!(uplink_settings_from(&partial).is_none());
    assert_eq!(engine_id_from(&env(&[])), None);
}
