//! `MoQ` ingest end to end (docs/architecture/moq-ingest.md): the lease routes
//! mint a single-use ticket, a real moq-tokio publisher dials the HTTP/3
//! front door's `/moq/ingest/{id}` with it, and the hub's ring receives its
//! frames. Covers revoke, takeover, namespace and grant refusals, oversized
//! frames and catalogs, ticket reuse, `token=`, and ticket redaction in logs.
#![cfg(feature = "moq-transport")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use multiview_control::moq_startup::MoqWt;
use multiview_h3::{EndpointParts, H3Endpoint, H3Limits, WtHandler};
use multiview_moq::ingest::{
    close_code, EndReason, IngestHub, IngestLimits, LeaseState, Refusal, SourcePolicy,
    DEFAULT_LIMITS,
};
use multiview_moq::provider::Runtime;
use tokio_rustls::rustls;
use tower::ServiceExt;

mod support;

const TIMEOUT: Duration = Duration::from_secs(10);
const SOURCE: &str = "phone";
const TOKEN: &str = "source-token-0123456789";

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

struct Door {
    _endpoint: H3Endpoint,
    hub: Arc<IngestHub>,
    router: axum::Router,
}

async fn door(limits: IngestLimits) -> Door {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![ck.cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(ck.signing_key.serialize_der().into()),
        )
        .unwrap();
    let hub = Arc::new(IngestHub::with_limits(
        HashMap::from([(SOURCE.to_owned(), SourcePolicy { audio: true })]),
        limits,
    ));
    let runtime = Runtime::external("https://localhost/moq".into(), "moq-transport-16").unwrap();
    let wt: Arc<dyn WtHandler> = Arc::new(
        MoqWt::new(runtime, None)
            .unwrap()
            .with_ingest(Arc::clone(&hub), None),
    );
    let socket = std::net::UdpSocket::bind("[::1]:0").unwrap();
    let socket = noq::Runtime::wrap_udp_socket(&noq::TokioRuntime, socket).unwrap();
    let (_signal, watch) = tokio::sync::watch::channel(false);
    let site = Arc::new(multiview_control::h3_site::H3Site::new(
        axum::Router::new(),
        watch,
    ));
    let endpoint = H3Endpoint::start(EndpointParts {
        socket,
        endpoint: noq::EndpointConfig::default(),
        incoming: (64, 4 * 1024 * 1024),
        tls: Arc::new(tls),
        runtime: tokio::runtime::Handle::current(),
        site,
        wt: Some(wt),
        limits: H3Limits::default(),
        peers: None,
        refuse_source: None,
        retry_above_handshakes: None,
        retry_counter: None,
    })
    .await
    .unwrap();
    let addr = endpoint.local_addr().unwrap();
    let wiring = multiview_control::moq_publish::MoqIngest::new(
        Arc::clone(&hub),
        &format!("https://[::1]:{}/moq", addr.port()),
        "moq-transport-16",
        HashMap::from([(SOURCE.to_owned(), TOKEN.to_owned())]),
    );
    let router = support::harness_with(|state| state.with_moq_ingest(wiring)).router;
    Door {
        _endpoint: endpoint,
        hub,
        router,
    }
}

async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let response = router
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    )
}

async fn lease(door: &Door) -> serde_json::Value {
    let (status, body) = call(
        &door.router,
        "POST",
        &format!("/api/v1/sources/{SOURCE}/moq-publish"),
        Some(TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// The publisher side: a moq-tokio client announcing `broadcast` with a hang
/// catalog and an H.264 track.
struct Publisher {
    connection: moq_tokio::Connection,
    video: moq_net::track::Producer,
    _catalog: moq_net::track::Producer,
    _broadcast: moq_net::broadcast::Producer,
    _origin: moq_net::origin::Producer,
}

fn catalog_json(video: &str, audio: &str) -> String {
    format!(r#"{{"video":{{"renditions":{{{video}}}}},"audio":{{"renditions":{{{audio}}}}}}}"#)
}

const VIDEO_720: &str =
    r#""video":{"codec":"avc3.42c01f","codedWidth":1280,"codedHeight":720,"framerate":30.0}"#;

async fn publish(
    door: &Door,
    url: &str,
    broadcast: &str,
    catalog: &str,
) -> Result<Publisher, moq_tokio::Error> {
    let origin = moq_tokio::origin::spawn();
    let producer = origin.create_broadcast(broadcast).unwrap();
    producer.announce(moq_net::origin::Route::default()).unwrap();
    let mut catalog_track = producer
        .create_track(
            "catalog.json",
            hang::catalog::Catalog::<()>::default_track_info(),
        )
        .unwrap();
    catalog_track
        .write_frame(
            moq_net::Timestamp::from_millis(0).unwrap(),
            bytes::Bytes::from(catalog.to_owned()),
        )
        .unwrap();
    let video = producer
        .create_track(
            "video",
            hang::container::track_info(hang::catalog::PRIORITY.video),
        )
        .unwrap();
    let mut config = moq_tokio::connect::Config::default();
    config.tls.insecure = Some(true);
    config.bind = Some("[::1]:0".parse().unwrap());
    config.version = vec!["moq-transport-16".parse().unwrap()];
    let client = config
        .init(moq_tokio::quic::Config::default())
        .unwrap()
        .with_publisher(origin.consume());
    let _ = door;
    let connection = tokio::time::timeout(
        TIMEOUT,
        client
            .with_reconnect(false)
            .connect(url.parse::<url::Url>().unwrap())
            .established(),
    )
    .await
    .expect("connect timed out")?;
    Ok(Publisher {
        connection,
        video,
        _catalog: catalog_track,
        _broadcast: producer,
        _origin: origin,
    })
}

/// One H.264 group: an IDR AU then `deltas` P AUs, plus the empty
/// end-of-group frame moq-mux writes (stamped at the next group's start).
fn write_group(video: &mut moq_net::track::Producer, start_us: u64, deltas: u64, size: usize) {
    let mut group = video.append_group().unwrap();
    let mut au = |pts: u64, nal: u8| {
        let mut payload = vec![0, 0, 0, 1, nal];
        payload.resize(size.max(5), 0x11);
        let mut wire = bytes::BytesMut::new();
        hang::container::Frame {
            timestamp: hang::container::Timestamp::from_micros(pts).unwrap(),
            payload: bytes::Bytes::from(payload),
        }
        .encode(&mut wire)
        .unwrap();
        group
            .write_frame(moq_net::Timestamp::from_micros(pts).unwrap(), wire.freeze())
            .unwrap();
    };
    au(start_us, 0x65);
    for n in 1..=deltas {
        au(start_us + n * 33_333, 0x41);
    }
    let mut wire = bytes::BytesMut::new();
    let next = start_us + (deltas + 1) * 33_333;
    hang::container::Frame {
        timestamp: hang::container::Timestamp::from_micros(next).unwrap(),
        payload: bytes::Bytes::new(),
    }
    .encode(&mut wire)
    .unwrap();
    group
        .write_frame(
            moq_net::Timestamp::from_micros(next).unwrap(),
            wire.freeze(),
        )
        .unwrap();
    group.finish().unwrap();
}

async fn take_publisher(hub: &IngestHub) -> multiview_moq::ingest::IngestPublisher {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Some(p) = hub.take_publisher(SOURCE) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("catalog accepted in time")
}

async fn drain(
    publisher: &multiview_moq::ingest::IngestPublisher,
    want: usize,
) -> Vec<multiview_moq::ingest::IngestUnit> {
    let mut units = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, async {
        while units.len() < want {
            match publisher.ring.pop() {
                Some(u) => units.push(u),
                None => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await;
    units
}

async fn closed_code(publisher: &Publisher) -> Option<u16> {
    let err = tokio::time::timeout(TIMEOUT, publisher.connection.closed())
        .await
        .expect("session closed in time")
        .err()?;
    match err {
        moq_tokio::Error::MoqNet(moq_net::Error::App(code)) => Some(code),
        other => {
            let text = format!("{other:?}");
            // The transport may surface the application close code wrapped.
            [
                close_code::REVOKED,
                close_code::EXPIRED,
                close_code::TAKEN_OVER,
                close_code::REFUSED,
            ]
            .into_iter()
            .find(|c| text.contains(&format!("App({c})")))
        }
    }
}

fn state_of(hub: &IngestHub, lease_id: &str) -> multiview_moq::ingest::LeaseStatus {
    hub.status(SOURCE, lease_id).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leased_publisher_reaches_the_ring_without_end_of_group_markers() {
    let door = door(DEFAULT_LIMITS).await;
    let body = lease(&door).await;
    assert_eq!(body["broadcast"], SOURCE);
    assert_eq!(body["protocol"], "moq-transport-16");
    let url = body["url"].as_str().unwrap();
    assert!(url.contains(&format!("/moq/ingest/{SOURCE}?ticket=")));
    let lease_id = body["lease_id"].as_str().unwrap();
    assert_eq!(state_of(&door.hub, lease_id).state, LeaseState::Waiting);

    let mut publisher = publish(&door, url, SOURCE, &catalog_json(VIDEO_720, ""))
        .await
        .unwrap();
    let taken = take_publisher(&door.hub).await;
    assert_eq!(
        taken.tracks.video.as_ref().unwrap().coded,
        Some((1280, 720))
    );
    write_group(&mut publisher.video, 0, 29, 1000);
    write_group(&mut publisher.video, 1_000_000, 29, 1000);
    let units = drain(&taken, 60).await;
    assert_eq!(units.len(), 60, "every AU of both groups");
    // Regression: the empty end-of-group frame is never handed on, so the
    // next IDR's timestamp is not duplicated.
    assert!(units.iter().all(|u| !u.data.is_empty()));
    let idrs: Vec<u64> = units
        .iter()
        .filter(|u| u.keyframe)
        .map(|u| u.pts_us)
        .collect();
    assert_eq!(idrs, vec![0, 1_000_000]);
    let mut pts: Vec<u64> = units.iter().map(|u| u.pts_us).collect();
    pts.dedup();
    assert_eq!(pts.len(), 60, "no duplicated timestamps");

    taken.status.mark_video_decoded(true);
    let (status, json) = call(
        &door.router,
        "GET",
        &format!("/api/v1/sources/{SOURCE}/moq-publish/{lease_id}"),
        Some(TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["state"], "receiving");
    assert_eq!(json["receiving"]["video"], true);
    assert_eq!(json["receiving"]["audio"], false);
    assert_eq!(json["decoded_keyframe"], true);

    // DELETE revokes the live session: closed with 403, status says so.
    let generation = body["generation"].as_u64().unwrap();
    let (status, json) = call(
        &door.router,
        "DELETE",
        &format!("/api/v1/sources/{SOURCE}/moq-publish/{lease_id}?generation={generation}"),
        Some(TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["revoked"], true);
    assert_eq!(closed_code(&publisher).await, Some(close_code::REVOKED));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let ended = state_of(&door.hub, lease_id);
    assert_eq!(ended.state, LeaseState::Ended);
    assert_eq!(ended.end_reason, Some(EndReason::Revoked));
    assert_eq!(door.hub.live_sessions(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tickets_are_single_use_and_token_query_is_refused() {
    let door = door(DEFAULT_LIMITS).await;
    let body = lease(&door).await;
    let url = body["url"].as_str().unwrap().to_owned();
    let as_token = url.replace("?ticket=", "?token=");
    assert!(
        publish(&door, &as_token, SOURCE, &catalog_json(VIDEO_720, ""))
            .await
            .is_err(),
        "?token= is refused at CONNECT"
    );
    let _first = publish(&door, &url, SOURCE, &catalog_json(VIDEO_720, ""))
        .await
        .unwrap();
    assert!(
        publish(&door, &url, SOURCE, &catalog_json(VIDEO_720, ""))
            .await
            .is_err(),
        "a used ticket is refused"
    );
    // A Write API key leases; a Read-only one and a key scoped to other
    // objects do not (BOLA).
    let path = format!("/api/v1/sources/{SOURCE}/moq-publish");
    assert_eq!(
        call(&door.router, "POST", &path, Some(support::OPERATOR_TOKEN))
            .await
            .0,
        StatusCode::CONFLICT,
        "a different identity while the token publisher is live"
    );
    assert_eq!(
        call(&door.router, "POST", &path, Some(support::VIEWER_TOKEN))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&door.router, "POST", &path, Some(support::SCOPED_TOKEN))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    // The lease routes refuse a missing / wrong credential.
    assert_eq!(
        call(&door.router, "POST", &path, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&door.router, "POST", &path, Some("wrong")).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &door.router,
            "POST",
            "/api/v1/sources/nope/moq-publish",
            Some(TOKEN)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redial_with_a_new_lease_takes_over_the_old_session() {
    let door = door(DEFAULT_LIMITS).await;
    let first = lease(&door).await;
    let old = publish(
        &door,
        first["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let _ = take_publisher(&door.hub).await;
    let second = lease(&door).await;
    assert!(second["generation"].as_u64() > first["generation"].as_u64());
    let mut new = publish(
        &door,
        second["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    assert_eq!(closed_code(&old).await, Some(close_code::TAKEN_OVER));
    let taken = take_publisher(&door.hub).await;
    write_group(&mut new.video, 0, 2, 100);
    assert_eq!(drain(&taken, 3).await.len(), 3, "the new session flows");
    assert_eq!(
        state_of(&door.hub, first["lease_id"].as_str().unwrap()).end_reason,
        Some(EndReason::TakenOver)
    );
    assert_eq!(door.hub.live_sessions(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_violations_close_the_session_with_422() {
    let limits = IngestLimits {
        max_video_frame: 64 * 1024,
        max_catalog: 2048,
        ..DEFAULT_LIMITS
    };
    let door = door(limits).await;
    let cases: Vec<(&str, String, Refusal)> = vec![
        (
            "other-broadcast",
            catalog_json(VIDEO_720, ""),
            Refusal::WrongNamespace,
        ),
        (
            SOURCE,
            catalog_json(
                r#""video":{"codec":"avc3.640033","codedWidth":3840,"codedHeight":2160}"#,
                "",
            ),
            Refusal::ResolutionTooHigh,
        ),
        (
            SOURCE,
            catalog_json(r#""video":{"codec":"hvc1.1.6.L93.B0"}"#, ""),
            Refusal::UnsupportedCodec,
        ),
        (
            SOURCE,
            format!(
                r#"{{"video":{{"renditions":{{{VIDEO_720}}}}},"x":"{}"}}"#,
                "a".repeat(4096)
            ),
            Refusal::BadCatalog,
        ),
    ];
    for (broadcast, catalog, refusal) in cases {
        let body = lease(&door).await;
        let p = publish(&door, body["url"].as_str().unwrap(), broadcast, &catalog)
            .await
            .unwrap();
        assert_eq!(
            closed_code(&p).await,
            Some(close_code::REFUSED),
            "{refusal:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let status = state_of(&door.hub, body["lease_id"].as_str().unwrap());
        assert_eq!(status.end_reason, Some(EndReason::Refused(refusal)));
        let (_, json) = call(
            &door.router,
            "GET",
            &format!(
                "/api/v1/sources/{SOURCE}/moq-publish/{}",
                body["lease_id"].as_str().unwrap()
            ),
            Some(TOKEN),
        )
        .await;
        assert_eq!(json["end_reason"], "refused");
        assert_eq!(json["refusal"], refusal.as_str());
    }

    // An oversized video frame.
    let body = lease(&door).await;
    let mut p = publish(
        &door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let _ = take_publisher(&door.hub).await;
    write_group(&mut p.video, 0, 0, 200 * 1024);
    assert_eq!(closed_code(&p).await, Some(close_code::REFUSED));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        state_of(&door.hub, body["lease_id"].as_str().unwrap()).end_reason,
        Some(EndReason::Refused(Refusal::FrameTooLarge))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ungranted_audio_track_is_refused() {
    let door = door(DEFAULT_LIMITS).await;
    // A source that refuses audio: the lease grants camera only.
    let hub = Arc::new(IngestHub::new(HashMap::from([(
        SOURCE.to_owned(),
        SourcePolicy { audio: false },
    )])));
    let issued = hub
        .issue(
            SOURCE,
            multiview_moq::ingest::LeaseRequest {
                identity: "t".into(),
                grants: multiview_moq::ingest::Grants {
                    camera: true,
                    mic: true,
                },
                expires_at: std::time::SystemTime::now() + Duration::from_secs(60),
                grant_id: None,
            },
        )
        .unwrap();
    assert!(!issued.grants.mic);
    drop(door);
    let tracks = multiview_moq::ingest::select_tracks(
        catalog_json(
            VIDEO_720,
            r#""audio":{"codec":"opus","sampleRate":48000,"numberOfChannels":2}"#,
        )
        .as_bytes(),
        issued.grants,
        &DEFAULT_LIMITS,
    );
    assert_eq!(tracks.unwrap_err(), Refusal::UngrantedTrack);
}

/// The ticket never reaches a log line: every tracing event during a lease,
/// a CONNECT, a reused-ticket refusal and a revoke is captured and searched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ticket_is_never_logged() {
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let sink = Sink::default();
    let writer = sink.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let door = door(DEFAULT_LIMITS).await;
    let body = lease(&door).await;
    let url = body["url"].as_str().unwrap().to_owned();
    let ticket = url.split("ticket=").nth(1).unwrap().to_owned();
    let p = publish(&door, &url, SOURCE, &catalog_json(VIDEO_720, ""))
        .await
        .unwrap();
    let _ = publish(&door, &url, SOURCE, &catalog_json(VIDEO_720, "")).await;
    door.hub.release(
        SOURCE,
        body["lease_id"].as_str().unwrap(),
        body["generation"].as_u64().unwrap(),
    );
    let _ = closed_code(&p).await;
    let logs = String::from_utf8_lossy(&sink.0.lock().unwrap()).into_owned();
    assert!(!logs.is_empty(), "events were captured");
    assert!(!logs.contains(&ticket), "ticket leaked into logs");
    assert!(!logs.contains(TOKEN), "source token leaked into logs");
}
