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
    clippy::too_many_lines,
    clippy::print_stderr
)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use multiview_control::account_grant::{
    AccountGrants, EndReason as AccountEnd, GrantTrust, Revoke, DEFAULT_ISSUER, GRANT_PREFIX,
    GRANT_TYP,
};
use multiview_control::moq_startup::MoqWt;
use multiview_h3::{EndpointParts, H3Endpoint, H3Limits, WtHandler};
use multiview_moq::ingest::{
    close_code, Degradation, EndReason, IngestHub, IngestLimits, LeaseState, Refusal, SourcePolicy,
    UnitKind, DEFAULT_LIMITS,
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
    protocol: &'static str,
}

async fn door(limits: IngestLimits) -> Door {
    door_on(limits, "moq-transport-16").await
}

/// The protocols the front door can be configured with (`moq_startup`).
const PROTOCOLS: [&str; 2] = ["moq-transport-16", "moq-transport-18"];

async fn door_on(limits: IngestLimits, protocol: &'static str) -> Door {
    door_with(limits, protocol, &[(SOURCE, TOKEN)]).await
}

/// A door serving `sources` (id, token).
async fn door_with(limits: IngestLimits, protocol: &'static str, sources: &[(&str, &str)]) -> Door {
    door_full(limits, protocol, sources, None).await
}

/// A door whose account sessions are `grants` (the engine's own store, as
/// the binary installs it: the lease route and the CONNECT both use it).
async fn door_full(
    limits: IngestLimits,
    protocol: &'static str,
    sources: &[(&str, &str)],
    grants: Option<Arc<AccountGrants>>,
) -> Door {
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
        sources
            .iter()
            .map(|(id, _)| ((*id).to_owned(), SourcePolicy { audio: true }))
            .collect(),
        limits,
    ));
    let runtime = Runtime::external("https://localhost/moq".into(), protocol).unwrap();
    let wt: Arc<dyn WtHandler> = Arc::new(MoqWt::new(runtime, None).unwrap().with_ingest(
        Arc::clone(&hub),
        grants.clone().map(|g| {
            let shared: multiview_control::moq_publish::SharedPublishGrants = g;
            shared
        }),
    ));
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
        protocol,
        sources
            .iter()
            .map(|(id, token)| ((*id).to_owned(), (*token).to_owned()))
            .collect(),
    );
    let router = support::harness_with(|state| {
        let state = state.with_moq_ingest(wiring);
        match grants {
            Some(grants) => state.with_account_grants(grants),
            None => state,
        }
    })
    .router;
    Door {
        _endpoint: endpoint,
        hub,
        router,
        protocol,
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
    lease_for(door, SOURCE, TOKEN).await
}

async fn lease_for(door: &Door, source: &str, token: &str) -> serde_json::Value {
    let (status, body) = call(
        &door.router,
        "POST",
        &format!("/api/v1/sources/{source}/moq-publish"),
        Some(token),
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
    audio: moq_net::track::Producer,
    catalog: moq_net::track::Producer,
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
    producer
        .announce(moq_net::origin::Route::default())
        .unwrap();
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
    let audio = producer
        .create_track(
            "audio",
            hang::container::track_info(hang::catalog::PRIORITY.audio),
        )
        .unwrap();
    let mut config = moq_tokio::connect::Config::default();
    config.tls.insecure = Some(true);
    config.bind = Some("[::1]:0".parse().unwrap());
    config.version = vec![door.protocol.parse().unwrap()];
    let client = config
        .init(moq_tokio::quic::Config::default())
        .unwrap()
        .with_publisher(origin.consume());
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
        audio,
        catalog: catalog_track,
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

/// One audio group of `count` 20 ms Opus-sized frames from `start_us`.
fn write_audio(audio: &mut moq_net::track::Producer, start_us: u64, count: u64) {
    let mut group = audio.append_group().unwrap();
    for n in 0..count {
        let pts = start_us + n * 20_000;
        let mut wire = bytes::BytesMut::new();
        hang::container::Frame {
            timestamp: hang::container::Timestamp::from_micros(pts).unwrap(),
            payload: bytes::Bytes::from_static(&[0xfc, 0xff, 0xfe]),
        }
        .encode(&mut wire)
        .unwrap();
        group
            .write_frame(moq_net::Timestamp::from_micros(pts).unwrap(), wire.freeze())
            .unwrap();
    }
    group.finish().unwrap();
}

fn update_catalog(publisher: &mut Publisher, catalog: &str) {
    publisher
        .catalog
        .write_frame(
            moq_net::Timestamp::from_millis(0).unwrap(),
            bytes::Bytes::from(catalog.to_owned()),
        )
        .unwrap();
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(TIMEOUT, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

async fn take_publisher(hub: &IngestHub) -> multiview_moq::ingest::IngestPublisher {
    take_publisher_of(hub, SOURCE).await
}

async fn take_publisher_of(
    hub: &IngestHub,
    source: &str,
) -> multiview_moq::ingest::IngestPublisher {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Some(p) = hub.take_publisher(source) {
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
                close_code::OPERATOR_ENDED,
                close_code::TAKEN_OVER,
                close_code::REFUSED,
                close_code::SOURCE_REMOVED,
                close_code::MEMBER_REMOVED,
                close_code::ENGINE_UNLINKED,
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
    assert_eq!(taken.tracks.get().video.unwrap().coded, Some((1280, 720)));
    // A MoQ subscription joins at the latest group, so the second group is
    // written once the first has arrived (the subscription is then live).
    write_group(&mut publisher.video, 0, 29, 1000);
    let mut units = drain(&taken, 30).await;
    assert_eq!(units.len(), 30, "every AU of the first group");
    write_group(&mut publisher.video, 1_000_000, 29, 1000);
    units.extend(drain(&taken, 30).await);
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

    // DELETE (the publisher's own stop) ends the live session without an
    // application code; the status says `stopped` and the source is free.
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
    let code = closed_code(&publisher).await;
    assert!(
        code.is_none_or(|c| c != close_code::TAKEN_OVER && c != close_code::OPERATOR_ENDED),
        "an own stop is not a person's decision: {code:?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let ended = state_of(&door.hub, lease_id);
    assert_eq!(ended.state, LeaseState::Ended);
    assert_eq!(ended.end_reason, Some(EndReason::Stopped));
    assert_eq!(ended.reserved_ms, None, "an explicit stop frees the source");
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
    // Another source's static token is no credential for `nope`: 403, the
    // same as a wrong token on a known source (security delta 3). The 404
    // for an authenticated caller is pinned in
    // `an_unauthenticated_caller_cannot_tell_which_sources_exist`.
    assert_eq!(
        call(
            &door.router,
            "POST",
            "/api/v1/sources/nope/moq-publish",
            Some(TOKEN)
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_publishers_redial_supersedes_its_old_session_silently() {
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
    // The half-open old leg closes without a person's-decision code, so the
    // app's redial never fights itself.
    let code = closed_code(&old).await;
    assert!(
        code.is_none_or(|c| c != close_code::TAKEN_OVER),
        "superseded, not taken over: {code:?}"
    );
    let taken = take_publisher(&door.hub).await;
    write_group(&mut new.video, 0, 2, 100);
    assert_eq!(drain(&taken, 3).await.len(), 3, "the new session flows");
    assert_eq!(
        state_of(&door.hub, first["lease_id"].as_str().unwrap()).end_reason,
        Some(EndReason::Superseded)
    );
    assert_eq!(door.hub.live_sessions(), 1);

    // An operator end is a person's decision with its own close code (410),
    // and frees the source for another publisher.
    assert!(door.hub.end_source(SOURCE));
    assert_eq!(closed_code(&new).await, Some(close_code::OPERATOR_ENDED));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, json) = call(
        &door.router,
        "GET",
        &format!(
            "/api/v1/sources/{SOURCE}/moq-publish/{}",
            second["lease_id"].as_str().unwrap()
        ),
        Some(TOKEN),
    )
    .await;
    assert_eq!(json["end_reason"], "operator_ended");
    assert!(json["reserved_ms"].is_null());
    let (status, _) = call(
        &door.router,
        "POST",
        &format!("/api/v1/sources/{SOURCE}/moq-publish"),
        Some(support::OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "another publisher may now lease"
    );
}

/// 409/429/503 carry `Retry-After` (delta-seconds) and a problem type.
/// The lease route reads the hub's LIVE token (lead, item 6 security): a
/// rotated token works at once, the old one is refused with its own problem
/// type (`moq-token-changed`), the running session stays up, a removed token
/// is refused while API keys keep working, a removed source ends its session
/// as `source_removed`, and no token text appears in any response.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lease_route_follows_live_token_changes() {
    const ROTATED: &str = "rotated-token-9876543210";
    let door = door(DEFAULT_LIMITS).await;
    let body = lease(&door).await;
    let first_lease = body["lease_id"].as_str().unwrap().to_owned();
    let publisher = publish(
        &door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let route = format!("/api/v1/sources/{SOURCE}/moq-publish");

    door.hub
        .set_source(SOURCE, SourcePolicy { audio: true }, Some(ROTATED))
        .unwrap();
    let (status, body) = call(&door.router, "POST", &route, Some(TOKEN)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["type"], "/problems/moq-token-changed", "{body}");
    assert!(!body.to_string().contains(TOKEN) && !body.to_string().contains(ROTATED));
    assert_eq!(
        state_of(&door.hub, &first_lease).end_reason,
        None,
        "a token change never ends the running session"
    );
    drop(publisher);
    // The same publisher (identity "token") redials with the new token.
    let (status, body) = call(&door.router, "POST", &route, Some(ROTATED)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the rotated token works: {body}"
    );

    door.hub
        .set_source(SOURCE, SourcePolicy { audio: true }, None)
        .unwrap();
    let (status, body) = call(&door.router, "POST", &route, Some(ROTATED)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["type"], "/problems/moq-token-changed", "{body}");
    let (status, body) = call(&door.router, "POST", &route, Some(support::OPERATOR_TOKEN)).await;
    assert_ne!(status, StatusCode::FORBIDDEN, "API keys still work: {body}");
    assert_ne!(
        status,
        StatusCode::UNAUTHORIZED,
        "API keys still work: {body}"
    );

    // The token publisher's redial reservation holds the source against
    // the key's identity; an operator end frees it.
    assert!(door.hub.end_source(SOURCE));
    let body = lease_with(&door, support::OPERATOR_TOKEN).await;
    let live = publish(
        &door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    door.hub.remove_source(SOURCE);
    assert_eq!(
        closed_code(&live).await,
        Some(multiview_moq::ingest::close_code::SOURCE_REMOVED)
    );
}

async fn lease_with(door: &Door, bearer: &str) -> serde_json::Value {
    let mut tries = 0;
    loop {
        let (status, body) = call(
            &door.router,
            "POST",
            &format!("/api/v1/sources/{SOURCE}/moq-publish"),
            Some(bearer),
        )
        .await;
        if status == StatusCode::CREATED {
            return body;
        }
        // A superseded or conflicting holder clears within moments.
        tries += 1;
        assert!(tries < 50, "{status} {body}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_are_typed_problems_with_retry_after() {
    let door = door(DEFAULT_LIMITS).await;
    let body = lease(&door).await;
    let _p = publish(
        &door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let response = door
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/sources/{SOURCE}/moq-publish"))
                .header(
                    "authorization",
                    format!("Bearer {}", support::OPERATOR_TOKEN),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let retry: u64 = response.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(retry >= 1);
    let problem: serde_json::Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(problem["type"], "/problems/moq-publisher-conflict");
    let (status, problem) = call(
        &door.router,
        "POST",
        &format!("/api/v1/sources/{SOURCE}/moq-publish"),
        Some("wrong"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(problem["type"], "/problems/forbidden");
    // Ticket cap → 429 with Retry-After.
    for _ in 0..4 {
        let _ = call(
            &door.router,
            "POST",
            &format!("/api/v1/sources/{SOURCE}/moq-publish"),
            Some(TOKEN),
        )
        .await;
    }
    let response = door
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/sources/{SOURCE}/moq-publish"))
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key("retry-after"));
}

/// Security delta 3: the credential is checked before the source is looked
/// up. A caller that does not authenticate gets the same answer for an
/// unknown source as for a known one; and a status or close with a wrong
/// bearer is refused like a lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unauthenticated_caller_cannot_tell_which_sources_exist() {
    let door = door(DEFAULT_LIMITS).await;
    let body = lease(&door).await;
    let lease_id = body["lease_id"].as_str().unwrap();
    for bearer in [None, Some("wrong"), Some(TOKEN)] {
        let known = call(
            &door.router,
            "POST",
            &format!("/api/v1/sources/{SOURCE}/moq-publish"),
            // Another source's token is no credential here: like a wrong one.
            bearer.map(|b| if b == TOKEN { "wrong" } else { b }),
        )
        .await;
        let unknown = call(
            &door.router,
            "POST",
            "/api/v1/sources/nope/moq-publish",
            bearer,
        )
        .await;
        assert_eq!(
            (unknown.0, &unknown.1["type"]),
            (known.0, &known.1["type"]),
            "bearer {bearer:?}: unknown {unknown:?} vs known {known:?}"
        );
    }
    let path = format!("/api/v1/sources/{SOURCE}/moq-publish/{lease_id}");
    assert_eq!(
        call(&door.router, "GET", &path, Some("wrong")).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &door.router,
            "DELETE",
            &format!("{path}?generation={}", body["generation"]),
            Some("wrong")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&door.router, "GET", &path, Some(TOKEN)).await.0,
        StatusCode::OK
    );
    // An authenticated Write key still learns a source does not exist.
    assert_eq!(
        call(
            &door.router,
            "POST",
            "/api/v1/sources/nope/moq-publish",
            Some(support::OPERATOR_TOKEN)
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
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

    // An oversized video frame degrades: dropped with its group, reported,
    // and the session keeps flowing from the next group's keyframe.
    let body = lease(&door).await;
    let mut p = publish(
        &door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let taken = take_publisher(&door.hub).await;
    write_group(&mut p.video, 0, 2, 100);
    assert_eq!(drain(&taken, 3).await.len(), 3);
    write_group(&mut p.video, 100_000, 2, 200 * 1024);
    tokio::time::sleep(Duration::from_millis(300)).await;
    write_group(&mut p.video, 200_000, 2, 100);
    let after = drain(&taken, 3).await;
    assert_eq!(after.len(), 3, "the session continues after the oversize");
    assert!(
        after[0].keyframe && after[0].discontinuity,
        "resync at the keyframe"
    );
    let lease_id = body["lease_id"].as_str().unwrap();
    let status = state_of(&door.hub, lease_id);
    assert_eq!(status.end_reason, None);
    assert_eq!(status.degraded, Some(Degradation::FrameTooLarge));
    let (_, json) = call(
        &door.router,
        "GET",
        &format!("/api/v1/sources/{SOURCE}/moq-publish/{lease_id}"),
        Some(TOKEN),
    )
    .await;
    assert_eq!(json["degraded"], "frame_too_large");
    assert!(json["end_reason"].is_null());
}

/// Security review 4c: a flood of oversized frames (past the old hostile
/// line of 120 in 10 s) never closes the session: each oversize is skipped
/// unread (bounded cost), reported, and the next in-cap keyframe resumes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_oversize_flood_degrades_and_never_closes_the_session() {
    let limits = IngestLimits {
        max_video_frame: 1024,
        ..DEFAULT_LIMITS
    };
    let door = door(limits).await;
    let body = lease(&door).await;
    let mut p = publish(
        &door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let taken = take_publisher(&door.hub).await;
    // Paced so every group is read (a subscriber behind skips to the latest).
    for n in 0..140u64 {
        write_group(&mut p.video, n * 100_000, 1, 4 * 1024);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    write_group(&mut p.video, 15_000_000, 2, 100);
    let after = drain(&taken, 3).await;
    assert_eq!(after.len(), 3, "in-cap video flows after the flood");
    assert!(after[0].keyframe, "resumes at a keyframe");
    let lease_id = body["lease_id"].as_str().unwrap();
    let status = state_of(&door.hub, lease_id);
    assert_eq!(status.end_reason, None, "a flood never ends the session");
    assert_eq!(status.degraded, Some(Degradation::FrameTooLarge));
}

const AUDIO_OPUS: &str = r#""audio":{"codec":"opus","sampleRate":48000,"numberOfChannels":2}"#;

/// Security delta (catalog limits): a declared size or rate above the
/// limits is refused at the start (422), but a phone that raises it
/// mid-session through a new catalog keeps its broadcast: the session
/// degrades (pictures over the cap are dropped by the decoder), sound goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mid_session_catalog_over_the_limits_degrades() {
    let door = door(DEFAULT_LIMITS).await;
    let body = lease(&door).await;
    let lease_id = body["lease_id"].as_str().unwrap();
    let mut p = publish(
        &door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, AUDIO_OPUS),
    )
    .await
    .unwrap();
    let taken = take_publisher(&door.hub).await;
    write_audio(&mut p.audio, 0, 5);
    assert_eq!(drain(&taken, 5).await.len(), 5);
    let uhd =
        r#""video":{"codec":"avc3.640033","codedWidth":3840,"codedHeight":2160,"framerate":120.0}"#;
    update_catalog(&mut p, &catalog_json(uhd, AUDIO_OPUS));
    wait_until("the update is marked degraded", || {
        state_of(&door.hub, lease_id).degraded == Some(Degradation::ResolutionTooHigh)
    })
    .await;
    assert_eq!(state_of(&door.hub, lease_id).end_reason, None);
    write_audio(&mut p.audio, 200_000, 20);
    let audio = drain(&taken, 20).await;
    assert!(audio.iter().all(|u| u.kind == UnitKind::Audio));
    assert_eq!(audio.len(), 20, "sound goes on in the same session");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), p.connection.closed())
            .await
            .is_err(),
        "the broadcast is not closed"
    );
    assert_eq!(door.hub.live_sessions(), 1);
}

/// Owner rule (4): video leaves (heat, battery, camera taken) while audio
/// continues in the same session, and comes back later at a new coded size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_can_leave_and_return_while_audio_continues() {
    let door = door(DEFAULT_LIMITS).await;
    let body = lease(&door).await;
    let mut p = publish(
        &door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, AUDIO_OPUS),
    )
    .await
    .unwrap();
    let taken = take_publisher(&door.hub).await;
    write_group(&mut p.video, 0, 2, 100);
    write_audio(&mut p.audio, 0, 5);
    let units = drain(&taken, 8).await;
    assert_eq!(
        units.iter().filter(|u| u.kind == UnitKind::Video).count(),
        3
    );

    // Audio only.
    update_catalog(&mut p, &catalog_json("", AUDIO_OPUS));
    wait_until("video dropped by the catalog update", || {
        taken.tracks.get().video.is_none()
    })
    .await;
    write_audio(&mut p.audio, 100_000, 50);
    let audio_only = drain(&taken, 50).await;
    assert_eq!(audio_only.len(), 50, "audio keeps flowing without video");
    assert!(audio_only.iter().all(|u| u.kind == UnitKind::Audio));
    assert_eq!(
        state_of(&door.hub, body["lease_id"].as_str().unwrap()).end_reason,
        None
    );

    // Video back, after an encoder restart at a portrait size.
    let portrait =
        r#""video":{"codec":"avc3.640028","codedWidth":1080,"codedHeight":1920,"framerate":30.0}"#;
    update_catalog(&mut p, &catalog_json(portrait, AUDIO_OPUS));
    wait_until("video back at the portrait size", || {
        taken.tracks.get().video.as_ref().and_then(|v| v.coded) == Some((1080, 1920))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    write_group(&mut p.video, 1_200_000, 2, 100);
    let back = drain(&taken, 3).await;
    assert_eq!(back.len(), 3, "video flows again in the same session");
    assert!(back[0].keyframe);
    assert_eq!(door.hub.live_sessions(), 1);
}

/// Owner rule (2): a dropped connection leaves the source reserved for the
/// same publisher, who redials without operator action; another publisher
/// gets 409 meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_publisher_redials_into_its_reserved_source() {
    let door = door(DEFAULT_LIMITS).await;
    let first = lease(&door).await;
    let p = publish(
        &door,
        first["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let _ = take_publisher(&door.hub).await;
    drop(p); // the phone loses its network
    wait_until("the session to end on loss", || {
        door.hub.live_sessions() == 0
    })
    .await;
    let (_, json) = call(
        &door.router,
        "GET",
        &format!(
            "/api/v1/sources/{SOURCE}/moq-publish/{}",
            first["lease_id"].as_str().unwrap()
        ),
        Some(TOKEN),
    )
    .await;
    assert_eq!(json["state"], "ended");
    assert!(json["reserved_ms"].as_u64().unwrap() > 60_000, "{json}");
    assert_eq!(
        call(
            &door.router,
            "POST",
            &format!("/api/v1/sources/{SOURCE}/moq-publish"),
            Some(support::OPERATOR_TOKEN)
        )
        .await
        .0,
        StatusCode::CONFLICT,
        "another publisher cannot take the reserved source"
    );
    let again = lease(&door).await;
    let mut p = publish(
        &door,
        again["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let taken = take_publisher(&door.hub).await;
    write_group(&mut p.video, 0, 2, 100);
    assert_eq!(
        drain(&taken, 3).await.len(),
        3,
        "recovered without operator action"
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

/// Every log line this test binary emits from the moment [`captured`] is
/// first called: a process-wide subscriber, so events on every thread (the
/// endpoint's, the hub's, other tests') are captured. A thread-local
/// `set_default` is not enough: with tests running in parallel, a callsite
/// first hit on a thread without a subscriber can stay cached as never
/// interested, and a mutation that logs the ticket went unnoticed in 6 of
/// 8 full-suite runs.
fn captured() -> &'static Arc<Mutex<Vec<u8>>> {
    #[derive(Clone)]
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
    static SINK: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    SINK.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let writer = Sink(Arc::clone(&buf));
        // DEBUG, not TRACE: the transport's per-packet TRACE lines from
        // every parallel test would grow this buffer by hundreds of MB.
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("one global subscriber");
        tracing::callsite::rebuild_interest_cache();
        buf
    })
}

/// The ticket never reaches a log line: every tracing event during a lease,
/// a CONNECT, a reused-ticket refusal and a revoke is captured and searched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ticket_is_never_logged() {
    let sink = captured();
    let from = sink.lock().unwrap().len();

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
    tokio::time::sleep(Duration::from_millis(200)).await;
    let logs = String::from_utf8_lossy(&sink.lock().unwrap()[from..]).into_owned();
    assert!(
        logs.contains("moq ingest session up"),
        "this test's own session events were captured"
    );
    assert!(!logs.contains(&ticket), "ticket leaked into logs");
    assert!(!logs.contains(TOKEN), "source token leaked into logs");
}

/// Everything the hub hands on, with when it arrived (a background drain, so
/// the bounded ring never overflows while a test counts).
fn collect(
    publisher: &multiview_moq::ingest::IngestPublisher,
) -> Arc<Mutex<Vec<(std::time::Instant, multiview_moq::ingest::IngestUnit)>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let ring = Arc::clone(&publisher.ring);
    let out = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            while let Some(unit) = ring.pop() {
                out.lock().unwrap().push((std::time::Instant::now(), unit));
            }
            if ring.is_ended() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    seen
}

fn counts(
    seen: &Mutex<Vec<(std::time::Instant, multiview_moq::ingest::IngestUnit)>>,
) -> (usize, usize) {
    let seen = seen.lock().unwrap();
    let video = seen
        .iter()
        .filter(|(_, u)| u.kind == UnitKind::Video)
        .count();
    (video, seen.len() - video)
}

/// One audio group of `count` 20 ms frames at an explicit group sequence.
fn write_audio_at(audio: &mut moq_net::track::Producer, sequence: u64, start_us: u64, count: u64) {
    let mut group = audio
        .create_group(moq_net::group::Info::from(sequence))
        .unwrap();
    for n in 0..count {
        let pts = start_us + n * 20_000;
        let mut wire = bytes::BytesMut::new();
        hang::container::Frame {
            timestamp: hang::container::Timestamp::from_micros(pts).unwrap(),
            payload: bytes::Bytes::from_static(&[0xfc, 0xff, 0xfe]),
        }
        .encode(&mut wire)
        .unwrap();
        group
            .write_frame(moq_net::Timestamp::from_micros(pts).unwrap(), wire.freeze())
            .unwrap();
    }
    group.finish().unwrap();
}

/// A live publisher with a warmed-up subscription on both tracks, and the
/// unit counts the warm-up left.
async fn warmed(
    door: &Door,
) -> (
    Publisher,
    multiview_moq::ingest::IngestPublisher,
    Arc<Mutex<Vec<(std::time::Instant, multiview_moq::ingest::IngestUnit)>>>,
    (usize, usize),
) {
    let body = lease(door).await;
    let mut p = publish(
        door,
        body["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, AUDIO_OPUS),
    )
    .await
    .unwrap();
    let taken = take_publisher(&door.hub).await;
    let seen = collect(&taken);
    write_group(&mut p.video, 0, 14, 200);
    write_audio(&mut p.audio, 0, 5);
    wait_until("the warm-up reached the hub", || {
        let (v, a) = counts(&seen);
        v >= 15 && a >= 5
    })
    .await;
    let base = counts(&seen);
    (p, taken, seen, base)
}

/// The emulator run that lost 4-6 % of audio: a phone descheduled for half a
/// second then writes its backlog at once. Over real QUIC every audio and
/// video unit of the burst must reach the hub, in order, within the lead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_publishers_burst_is_delivered_whole() {
    for protocol in PROTOCOLS {
        burst_on(protocol).await;
    }
    // moq-transport-14 (in-band setup) cannot reach this path: the HTTP/3
    // door answers its CONNECT 400 (wt-protocol must name the configured
    // version), so a phone is always on the configured version here.
}

async fn burst_on(protocol: &'static str) {
    let door = door_on(DEFAULT_LIMITS, protocol).await;
    let (mut p, _taken, seen, base) = warmed(&door).await;
    let (mut sent_v, mut sent_a) = (0usize, 0usize);
    // 3 s of media: 100 ms audio groups (5 x 20 ms), 500 ms video groups
    // (IDR + 14 at 30 fps). From 1.0 s to 1.5 s the phone is descheduled:
    // those groups are written in one burst at 1.5 s.
    let start = tokio::time::Instant::now();
    let mut burst_end = None;
    for step in 0..30u64 {
        let media_us = 500_000 + step * 100_000;
        if !(10..15).contains(&step) {
            tokio::time::sleep_until(start + Duration::from_millis(step * 100)).await;
        }
        if step % 5 == 0 {
            write_group(&mut p.video, media_us, 14, 200);
            sent_v += 15;
        }
        write_audio(&mut p.audio, media_us, 5);
        sent_a += 5;
        if step == 14 {
            burst_end = Some(std::time::Instant::now());
        }
    }
    let _ = burst_end;
    let want = (base.0 + sent_v, base.1 + sent_a);
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while counts(&seen) != want {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let got = counts(&seen);
    assert_eq!(
        (got.0 - base.0, got.1 - base.1),
        (sent_v, sent_a),
        "{protocol}: units delivered (video, audio) after a 500 ms stall and burst"
    );
    eprintln!(
        "{protocol}: stall 500 ms + burst: video {}/{sent_v}, audio {}/{sent_a}",
        got.0 - base.0,
        got.1 - base.1
    );
    let seen = seen.lock().unwrap();
    for kind in [UnitKind::Video, UnitKind::Audio] {
        let pts: Vec<u64> = seen
            .iter()
            .filter(|(_, u)| u.kind == kind)
            .map(|(_, u)| u.pts_us)
            .collect();
        assert!(
            pts.windows(2).all(|w| w[0] < w[1]),
            "{kind:?} delivered in timestamp order"
        );
    }
}

/// Groups arriving out of order (a lost or delayed QUIC stream): each later
/// group is written 40 ms before the one it follows. Every unit is
/// delivered, in sequence order, and the late one is not skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reordered_groups_are_delivered_in_sequence() {
    let door = door(DEFAULT_LIMITS).await;
    let (mut p, _taken, seen, base) = warmed(&door).await;
    let mut sent = 0usize;
    // Audio group 0 was the warm-up; pairs (2,1), (4,3), ... follow.
    for pair in 0..10u64 {
        let first = 1 + pair * 2;
        let media = |seq: u64| seq * 100_000;
        write_audio_at(&mut p.audio, first + 1, media(first + 1), 5);
        tokio::time::sleep(Duration::from_millis(40)).await;
        write_audio_at(&mut p.audio, first, media(first), 5);
        sent += 10;
        tokio::time::sleep(Duration::from_millis(160)).await;
    }
    let want = base.1 + sent;
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while counts(&seen).1 != want {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(counts(&seen).1 - base.1, sent, "audio units delivered");
    let pts: Vec<u64> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, u)| u.kind == UnitKind::Audio)
        .map(|(_, u)| u.pts_us)
        .collect();
    assert!(
        pts.windows(2).all(|w| w[0] < w[1]),
        "audio in sequence order: {pts:?}"
    );
}

/// A group that stalls mid-way (its stream stuck on the link) must not hold
/// the audio behind it past the budget (lead + margin, 200 ms by default):
/// later groups flow on time, the stalled group's missing tail is counted
/// as skipped, never waited for forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_group_does_not_hold_later_audio_past_the_budget() {
    let door = door(DEFAULT_LIMITS).await;
    let (mut p, taken, seen, base) = warmed(&door).await;
    // Group 1: two frames, then never finished.
    let mut stuck = p
        .audio
        .create_group(moq_net::group::Info::from(1u64))
        .unwrap();
    for n in 0..2u64 {
        let pts = 100_000 + n * 20_000;
        let mut wire = bytes::BytesMut::new();
        hang::container::Frame {
            timestamp: hang::container::Timestamp::from_micros(pts).unwrap(),
            payload: bytes::Bytes::from_static(&[0xfc, 0xff, 0xfe]),
        }
        .encode(&mut wire)
        .unwrap();
        stuck
            .write_frame(moq_net::Timestamp::from_micros(pts).unwrap(), wire.freeze())
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let written = std::time::Instant::now();
    for seq in 2..8u64 {
        write_audio_at(&mut p.audio, seq, seq * 100_000, 5);
    }
    let want = base.1 + 2 + 30;
    wait_until("later audio delivered", || counts(&seen).1 >= want).await;
    let last_at = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, u)| u.kind == UnitKind::Audio)
        .map(|(at, _)| *at)
        .max()
        .unwrap();
    let held = last_at.duration_since(written);
    assert!(
        held < Duration::from_millis(600),
        "later audio held {held:?} behind a stalled group"
    );
    let pts: Vec<u64> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, u)| u.kind == UnitKind::Audio)
        .map(|(_, u)| u.pts_us)
        .collect();
    assert!(pts.windows(2).all(|w| w[0] < w[1]), "in order: {pts:?}");
    let loss = taken.status.loss(UnitKind::Audio).get();
    assert_eq!(loss.groups_skipped, 1, "the stalled group is counted");
    drop(stuck);
}

/// The refusal reaches the publisher as its code, never a bare close (a
/// bare close makes the app redial a permanent refusal for ever): the
/// refusal lands right after connect, before the publisher's subscribe
/// settles, so this is repeated to show the race is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_early_refusal_always_reaches_the_publisher_as_422() {
    let door = door(DEFAULT_LIMITS).await;
    let too_big = catalog_json(
        r#""video":{"codec":"avc3.640033","codedWidth":3840,"codedHeight":2160}"#,
        "",
    );
    let mut bare = 0;
    for _ in 0..50 {
        let body = lease(&door).await;
        let p = publish(&door, body["url"].as_str().unwrap(), SOURCE, &too_big)
            .await
            .unwrap();
        let err = tokio::time::timeout(TIMEOUT, p.connection.closed())
            .await
            .expect("session closed in time");
        if !matches!(
            &err,
            Err(moq_tokio::Error::MoqNet(
                moq_net::Error::App(close_code::REFUSED)
                    | moq_net::Error::Session(moq_net::SessionError::App(close_code::REFUSED))
            ))
        ) {
            eprintln!("refusal seen as {err:?}");
            bare += 1;
        }
        // The slot was released before the close was sent: a redial loop
        // of refused sessions never holds one.
        assert_eq!(door.hub.live_sessions(), 0, "slot released by the close");
    }
    assert_eq!(bare, 0, "refusals seen as a bare close, of 50");
    // Every refused session is finished: none holds a session slot.
    wait_until("refused sessions released", || {
        door.hub.live_sessions() == 0
    })
    .await;
}

/// A hostile publisher opens many audio groups and never finishes them.
/// The hub reads at most a bounded number at once, abandons the stalled
/// ones within the budget, and later audio still flows; the session lives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unfinished_groups_stay_bounded_and_later_audio_flows() {
    let door = door(DEFAULT_LIMITS).await;
    let (mut p, taken, seen, base) = warmed(&door).await;
    let mut open = Vec::new();
    // 100: under the door's 128 concurrent QUIC streams, which already cap
    // how many unfinished groups (16 MiB connection window) a sender holds.
    for seq in 1..=100u64 {
        let mut group = p
            .audio
            .create_group(moq_net::group::Info::from(seq))
            .unwrap();
        let mut wire = bytes::BytesMut::new();
        hang::container::Frame {
            timestamp: hang::container::Timestamp::from_micros(seq * 100_000).unwrap(),
            payload: bytes::Bytes::from(vec![0xfc; 8 * 1024]),
        }
        .encode(&mut wire)
        .unwrap();
        group
            .write_frame(
                moq_net::Timestamp::from_micros(seq * 100_000).unwrap(),
                wire.freeze(),
            )
            .unwrap();
        open.push(group);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    for seq in 101..=105u64 {
        write_audio_at(&mut p.audio, seq, seq * 100_000, 5);
    }
    wait_until("audio after the open groups", || {
        seen.lock()
            .unwrap()
            .iter()
            .any(|(_, u)| u.kind == UnitKind::Audio && u.pts_us >= 105 * 100_000)
    })
    .await;
    let loss = taken.status.loss(UnitKind::Audio).get();
    assert!(
        loss.groups_skipped > 0,
        "stalled groups are counted: {loss:?}"
    );
    assert!(counts(&seen).1 > base.1);
    assert_eq!(door.hub.live_sessions(), 1, "the session lives");
    drop(open);
}

/// One session flooding its held-bytes budget (video groups that never
/// finish, frames at the size limit) costs a healthy session on the same
/// hub nothing: every one of the healthy session's units arrives. The
/// budget is fixed per session, never a shared pool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flooding_session_costs_another_nothing() {
    const OTHER: &str = "phone-b";
    const OTHER_TOKEN: &str = "source-token-b-0123456789";
    let door = door_with(
        DEFAULT_LIMITS,
        "moq-transport-16",
        &[(SOURCE, TOKEN), (OTHER, OTHER_TOKEN)],
    )
    .await;
    let catalog = catalog_json(VIDEO_720, AUDIO_OPUS);
    let flood_lease = lease_for(&door, SOURCE, TOKEN).await;
    let flood = publish(
        &door,
        flood_lease["url"].as_str().unwrap(),
        SOURCE,
        &catalog,
    )
    .await
    .unwrap();
    let _flood_taken = take_publisher_of(&door.hub, SOURCE).await;
    let good_lease = lease_for(&door, OTHER, OTHER_TOKEN).await;
    let mut good = publish(&door, good_lease["url"].as_str().unwrap(), OTHER, &catalog)
        .await
        .unwrap();
    let good_taken = take_publisher_of(&door.hub, OTHER).await;
    let seen = collect(&good_taken);
    // The flood: 8 video groups, each one near-limit frame, never finished.
    let big = DEFAULT_LIMITS.max_video_frame - 64;
    let mut open = Vec::new();
    for n in 0..8u64 {
        let mut group = flood.video.append_group().unwrap();
        let mut payload = vec![0, 0, 0, 1, 0x65];
        payload.resize(big, 0x11);
        let mut wire = bytes::BytesMut::new();
        hang::container::Frame {
            timestamp: hang::container::Timestamp::from_micros(n * 500_000).unwrap(),
            payload: bytes::Bytes::from(payload),
        }
        .encode(&mut wire)
        .unwrap();
        group
            .write_frame(
                moq_net::Timestamp::from_micros(n * 500_000).unwrap(),
                wire.freeze(),
            )
            .unwrap();
        open.push(group);
    }
    // The healthy session, meanwhile: 3 s of video and audio.
    let mut sent = (0, 0);
    for g in 0..6u64 {
        write_group(&mut good.video, g * 500_000, 14, 2_000);
        sent.0 += 15;
        for a in 0..5u64 {
            write_audio_at(&mut good.audio, g * 5 + a, g * 500_000 + a * 100_000, 5);
            sent.1 += 5;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while counts(&seen) != sent && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let audio_seq: Vec<u64> = {
        let seen = seen.lock().unwrap();
        let mut pts: Vec<u64> = seen
            .iter()
            .filter(|(_, u)| u.kind == UnitKind::Audio)
            .map(|(_, u)| u.pts_us / 100_000)
            .collect();
        pts.dedup();
        pts
    };
    assert_eq!(
        counts(&seen),
        sent,
        "healthy units (video, audio) delivered; audio groups seen {audio_seq:?}, audio loss {:?}, video loss {:?}",
        good_taken.status.loss(UnitKind::Audio).get(),
        good_taken.status.loss(UnitKind::Video).get(),
    );
    let loss = good_taken.status.loss(UnitKind::Audio).get();
    assert_eq!(
        loss,
        multiview_moq::ingest::TrackLossCounts::default(),
        "healthy audio lost nothing"
    );
    let loss = good_taken.status.loss(UnitKind::Video).get();
    assert_eq!(
        loss,
        multiview_moq::ingest::TrackLossCounts::default(),
        "healthy video lost nothing"
    );
    drop(open);
}

// ---- Account sessions (Android connect): the engine's own store. ----

const ENGINE: &str = "mch_moq_engine";

fn account_key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[11; 32])
}

fn account_store() -> Arc<AccountGrants> {
    Arc::new(AccountGrants::new(GrantTrust {
        issuer: DEFAULT_ISSUER.into(),
        engine_id: ENGINE.into(),
        keys: HashMap::from([("k1".to_owned(), account_key().verifying_key())]),
    }))
}

/// A signed grant for `obj` with `ops`, redeemed into a session; returns
/// (session id, session token).
fn account_session(grants: &AccountGrants, obj: &str, ops: &[&str], jti: &str) -> (String, String) {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use ed25519_dalek::Signer as _;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let body = serde_json::json!({
        "iss": DEFAULT_ISSUER, "aud": format!("conspect-engine:{ENGINE}"),
        "sub": "usr_1", "org": "org_1", "ins": "ins_1", "eng": ENGINE,
        "obj": obj, "ops": ops, "jti": jti,
        "iat": now, "exp": now + 60, "sxp": now + 3600,
    });
    let h = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&serde_json::json!({"alg":"EdDSA","kid":"k1","typ":GRANT_TYP})).unwrap(),
    );
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&body).unwrap());
    let input = format!("{h}.{p}");
    let sig = account_key().sign(input.as_bytes());
    let grant = format!(
        "{GRANT_PREFIX}{input}.{}",
        URL_SAFE_NO_PAD.encode(sig.to_bytes())
    );
    let opened = grants.redeem(&grant, std::time::SystemTime::now()).unwrap();
    (opened.session_id, opened.session_token)
}

fn connected(grants: &AccountGrants, session_id: &str) -> bool {
    grants
        .sessions()
        .iter()
        .find(|s| s.session_id == session_id)
        .is_some_and(|s| s.connected)
}

/// The account sessions are the `MoQ` ingest's account seam (lead: the
/// `PublishGrants` adapter, as source tally): a `ces1.` session leases only
/// its own object, its CONNECT binds a named, probed `MoQ` leg, a revoke
/// ends the live publish with its own close code, and a later lease with
/// the same token is answered 410 with the exact end-reason slug.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_account_session_publishes_its_own_object_and_a_revoke_ends_it_live() {
    for protocol in PROTOCOLS {
        let grants = account_store();
        let door = door_full(
            DEFAULT_LIMITS,
            protocol,
            &[(SOURCE, TOKEN), ("studio", "studio-token-0123456789")],
            Some(Arc::clone(&grants)),
        )
        .await;
        let (session, token) = account_session(
            &grants,
            SOURCE,
            &["publish_camera", "publish_mic"],
            &format!("grt_{protocol}"),
        );
        // Another object: refused, nothing minted.
        let (status, _) = call(
            &door.router,
            "POST",
            "/api/v1/sources/studio/moq-publish",
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{protocol}: BOLA");
        let lease = lease_for(&door, SOURCE, &token).await;
        assert!(!connected(&grants, &session), "no leg before the CONNECT");
        // The minute sweep between lease and CONNECT ends nothing: the
        // session is in its redial grace and its ticket still claims.
        assert_eq!(grants.sweep(std::time::SystemTime::now()), 0);
        let publisher = publish(
            &door,
            lease["url"].as_str().unwrap(),
            SOURCE,
            &catalog_json(VIDEO_720, ""),
        )
        .await
        .unwrap();
        let _ = take_publisher(&door.hub).await;
        assert!(
            connected(&grants, &session),
            "{protocol}: the MoQ leg is bound"
        );
        // A sweep right after the CONNECT keeps the leg: the probe reads
        // the lease as live (connected, not yet decoding).
        assert_eq!(grants.sweep(std::time::SystemTime::now()), 0);
        assert!(
            connected(&grants, &session),
            "{protocol}: the probe keeps a live leg"
        );

        // The member is removed: the live publish ends now, with 423.
        assert_eq!(
            grants
                .revoke_grants(
                    &[Revoke {
                        grant_id: format!("grt_{protocol}"),
                        reason: AccountEnd::MemberRemoved,
                    }],
                    std::time::SystemTime::now(),
                )
                .map(|o| o.ended),
            Ok(1)
        );
        assert_eq!(
            closed_code(&publisher).await,
            Some(close_code::MEMBER_REMOVED),
            "{protocol}"
        );
        assert_eq!(
            state_of(&door.hub, lease["lease_id"].as_str().unwrap()).end_reason,
            Some(EndReason::MemberRemoved)
        );
        // The same token later: 410 with the exact slug, never a retry loop.
        let (status, body) = call(
            &door.router,
            "POST",
            &format!("/api/v1/sources/{SOURCE}/moq-publish"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::GONE, "{protocol}: {body}");
        assert!(
            body["type"].as_str().unwrap().ends_with("/member-removed"),
            "{protocol}: {body}"
        );
    }
}

/// A `MoQ` leg that goes away on its own (the phone's network) is dropped
/// by the sweep exactly once without ending the session: the redial grace
/// starts and the same token leases and publishes again. The publisher's
/// own DELETE drops exactly its leg.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_moq_leg_detaches_once_and_the_session_redials() {
    let grants = account_store();
    let door = door_full(
        DEFAULT_LIMITS,
        "moq-transport-16",
        &[(SOURCE, TOKEN)],
        Some(Arc::clone(&grants)),
    )
    .await;
    let (session, token) = account_session(&grants, SOURCE, &["publish_camera"], "grt_leg");
    let first = lease_for(&door, SOURCE, &token).await;
    let publisher = publish(
        &door,
        first["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let _ = take_publisher(&door.hub).await;
    assert!(connected(&grants, &session));
    // The network goes: the transport closes, the hub ends the leg.
    drop(publisher);
    let lease_id = first["lease_id"].as_str().unwrap().to_owned();
    wait_until("the hub ends the leg", || {
        state_of(&door.hub, &lease_id).state == LeaseState::Ended
    })
    .await;
    assert_eq!(
        grants.sweep(std::time::SystemTime::now()),
        0,
        "the session lives"
    );
    assert!(!connected(&grants, &session), "the dead leg is dropped");
    // Redial with the same session token.
    let second = lease_for(&door, SOURCE, &token).await;
    let again = publish(
        &door,
        second["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    let _ = take_publisher(&door.hub).await;
    assert!(connected(&grants, &session), "the redial binds a new leg");
    // A half-open redial: the phone dials again while this leg is still
    // up. The old leg closes with NO code (superseded: the app redials,
    // never a stop), the session keeps exactly one live MoQ leg.
    let third = lease_for(&door, SOURCE, &token).await;
    let newest = publish(
        &door,
        third["url"].as_str().unwrap(),
        SOURCE,
        &catalog_json(VIDEO_720, ""),
    )
    .await
    .unwrap();
    assert_eq!(
        closed_code(&again).await,
        None,
        "the own redial is never a stop"
    );
    assert_eq!(
        state_of(&door.hub, second["lease_id"].as_str().unwrap()).end_reason,
        Some(EndReason::Superseded)
    );
    let _ = take_publisher(&door.hub).await;
    assert!(connected(&grants, &session));
    // The next sweep drops the superseded leg by its probe (its lease
    // ended) and ends nothing: the session lives on its newest leg.
    assert_eq!(grants.sweep(std::time::SystemTime::now()), 0);
    assert!(connected(&grants, &session));
    let (again, second) = (newest, third);
    // The publisher's own stop: exactly this leg is dropped, the session
    // lives on (its redial grace runs).
    let (status, _) = call(
        &door.router,
        "DELETE",
        &format!(
            "/api/v1/sources/{SOURCE}/moq-publish/{}?generation={}",
            second["lease_id"].as_str().unwrap(),
            second["generation"].as_u64().unwrap()
        ),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!connected(&grants, &session), "the stopped leg is dropped");
    assert!(closed_code(&again)
        .await
        .is_none_or(|c| c != close_code::REVOKED));
    assert!(grants.sessions().iter().any(|s| s.session_id == session));
}
