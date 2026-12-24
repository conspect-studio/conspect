//! Interop probe (dev only, issue #1070): the engine's real HTTP/3 front-door
//! stack (`multiview_h3::H3Endpoint` + `MoqWt` over the real `Runtime::external`
//! lease path) on `[::1]`, reachable by a third-party `MoQ` client such as the
//! `moq-ffi` 0.4.x library the Android app ships.
//!
//! * `/moq/?ticket=…` — subscribe: an admitted lease publishing H.264 (avc1,
//!   length-prefixed, hang legacy container) exactly as the engine's MoQ output.
//! * `/moq/?probe-publish=1` — publish: the session is accepted with a
//!   subscriber origin; every announced broadcast, its `catalog.json` and the
//!   first frames of each catalog track are printed. This is NOT the ingest
//!   implementation, only a wire-level probe of what the client sends.
//!
//! Usage: `cargo run -p multiview-control --features moq-transport --example
//! moq_interop -- <annexb.h264> <ticket-out-file>`. Prints the port.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr
)]

use std::{net::SocketAddr, sync::Arc, time::Duration};

use multiview_control::moq_startup::MoqWt;
use multiview_h3::{EndpointParts, H3Endpoint, H3Limits, WtHandler};
use multiview_moq::{
    Packet, Window,
    av::AvWindow,
    provider::{Feed, Fence, Runtime},
};
use tokio_rustls::rustls;

/// Subscribe requests go to the real `MoqWt`; `probe-publish` to the probe.
struct Dispatch {
    moq: MoqWt,
}

struct Probe;

impl WtHandler for Dispatch {
    fn admit(
        &self,
        req: &axum::http::request::Parts,
        peer: SocketAddr,
    ) -> Result<multiview_h3::AdmitToken, axum::http::StatusCode> {
        if req
            .uri
            .query()
            .is_some_and(|q| q.contains("probe-publish=1"))
        {
            return Ok(Box::new(Probe));
        }
        self.moq.admit(req, peer)
    }
    fn accept(
        &self,
        session: multiview_h3::WtSession,
        token: multiview_h3::AdmitToken,
        req: axum::http::request::Parts,
        peer: SocketAddr,
    ) -> multiview_h3::BoxFuture<'static, ()> {
        if token.is::<Probe>() {
            let path = req.uri.to_string();
            return Box::pin(probe_publisher(session, path, peer));
        }
        self.moq.accept(session, token, req, peer)
    }
    fn protocols(&self) -> &[&'static str] {
        self.moq.protocols()
    }
}

async fn probe_publisher(session: multiview_h3::WtSession, path: String, peer: SocketAddr) {
    println!(
        "PUBLISH session from {peer} target={path} wt-protocol={:?}",
        moq_net::web_transport_trait::Session::protocol(&session)
    );
    let versions: moq_net::Versions = vec![
        "moq-transport-16".parse().unwrap(),
        "moq-transport-14".parse().unwrap(),
    ]
    .into();
    let server = moq_net::Server::new().with_versions(versions);
    let request = match server
        .accept_request(
            tokio::time::Instant::now().into_std(),
            moq_tokio::transport::Session::new(session),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            println!("PUBLISH setup failed: {e}");
            return;
        }
    };
    println!(
        "PUBLISH setup path={:?} role={:?} token_present={}",
        request.path(),
        request.role(),
        request.token().is_some()
    );
    let origin = moq_tokio::origin::spawn();
    let consumer = origin.consume();
    let (moq, driver) = match request.with_subscriber(origin).ok().await {
        Ok(v) => v,
        Err(e) => {
            println!("PUBLISH accept failed: {e}");
            return;
        }
    };
    println!("PUBLISH accepted version={}", moq.version());
    let driver = tokio::spawn(moq_net::time::run(driver));
    let mut announced = consumer.announced();
    let mut tasks = Vec::new();
    loop {
        tokio::select! {
            update = announced.next() => {
                let Some(update) = update else { break };
                println!("ANNOUNCE prefix={:?} kind={:?}", update.prefix.as_str(), update.kind);
                if !update.kind.is_active() { continue; }
                let prefix = update.prefix.as_str().to_owned();
                let consumer = consumer.clone();
                tasks.push(tokio::spawn(async move { dump_broadcast(consumer, prefix).await }));
            }
            err = moq.closed() => { println!("PUBLISH session closed: {err}"); break; }
            () = tokio::time::sleep(Duration::from_secs(10)) => {
                let s = moq.stats();
                println!("PUBLISH server stats rtt={:?} recv_rate={:?} bytes_received={:?} packets_lost={:?}",
                    s.rtt, s.estimated_recv_rate.map(moq_net::bandwidth::Rate::as_bps), s.bytes_received, s.packets_lost);
            }
        }
    }
    for t in tasks {
        t.abort();
    }
    driver.abort();
}

async fn dump_broadcast(consumer: moq_net::origin::Consumer, path: String) {
    let broadcast = match consumer.request_broadcast(path.as_str()).await {
        Ok(b) => b,
        Err(e) => {
            println!("BROADCAST {path} unresolved: {e}");
            return;
        }
    };
    let mut names = Vec::new();
    for catalog_name in ["catalog.json", "catalog"] {
        let Ok(track) = broadcast.track(catalog_name) else {
            continue;
        };
        let Ok(Ok(mut sub)) =
            tokio::time::timeout(Duration::from_secs(3), track.subscribe(None)).await
        else {
            println!("CATALOG {path}/{catalog_name}: no subscription");
            continue;
        };
        let Ok(Ok(Some(mut group))) =
            tokio::time::timeout(Duration::from_secs(5), sub.recv_group()).await
        else {
            continue;
        };
        let Ok(Ok(Some(frame))) =
            tokio::time::timeout(Duration::from_secs(5), group.read_frame()).await
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&frame.payload).into_owned();
        println!(
            "CATALOG {path}/{catalog_name} ({} bytes): {text}",
            frame.payload.len()
        );
        if catalog_name == "catalog.json" {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                for kind in ["video", "audio"] {
                    if let Some(r) = json[kind]["renditions"].as_object() {
                        for (name, cfg) in r {
                            names.push((kind, name.clone(), cfg["container"].clone()));
                        }
                    }
                }
            }
        }
    }
    for (kind, name, container) in names {
        let broadcast = broadcast.clone();
        let path = path.clone();
        tokio::spawn(async move {
            let Ok(track) = broadcast.track(&name) else {
                return;
            };
            let Ok(mut sub) = track.subscribe(None).await else {
                println!("TRACK {path}/{name}: subscribe failed");
                return;
            };
            let mut frames = 0u32;
            let mut groups = 0u32;
            while frames < 12 {
                let Ok(Ok(Some(mut group))) =
                    tokio::time::timeout(Duration::from_secs(5), sub.recv_group()).await
                else {
                    println!("TRACK {path}/{name}: no more groups");
                    return;
                };
                groups += 1;
                let mut index = 0;
                while let Ok(Ok(Some(frame))) =
                    tokio::time::timeout(Duration::from_secs(2), group.read_frame()).await
                {
                    let decoded = hang::container::Frame::decode(frame.payload.clone());
                    let (ts, head) = match &decoded {
                        Ok(f) => (
                            f.timestamp.as_micros().to_string(),
                            f.payload
                                .iter()
                                .take(8)
                                .map(|b| format!("{b:02x}"))
                                .collect::<String>(),
                        ),
                        Err(e) => (format!("undecodable({e})"), String::new()),
                    };
                    println!(
                        "FRAME {kind} {path}/{name} container={container} group={} idx={index} wire_len={} net_ts={:?} legacy_ts_us={ts} payload_head={head}",
                        group.sequence,
                        frame.payload.len(),
                        frame.timestamp,
                    );
                    index += 1;
                    frames += 1;
                    if frames >= 12 {
                        break;
                    }
                }
            }
            println!("TRACK {path}/{name}: {frames} frames over {groups} groups");
        });
    }
}

/// Split Annex-B access units (AUD-delimited) into length-prefixed AVCC and the avcC record.
fn annexb_to_avcc(data: &[u8]) -> (Vec<u8>, Vec<(Vec<u8>, bool)>) {
    let mut nals = Vec::new();
    let mut i = 0;
    let mut starts = Vec::new();
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    for (n, &s) in starts.iter().enumerate() {
        let mut e = starts.get(n + 1).map_or(data.len(), |&next| next - 3);
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        nals.push(&data[s..e]);
    }
    let sps = nals.iter().find(|n| n[0] & 0x1f == 7).unwrap().to_vec();
    let pps = nals.iter().find(|n| n[0] & 0x1f == 8).unwrap().to_vec();
    let mut avcc = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&sps);
    avcc.push(1);
    avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    avcc.extend_from_slice(&pps);
    let mut aus: Vec<(Vec<u8>, bool)> = Vec::new();
    for nal in nals {
        let ty = nal[0] & 0x1f;
        if ty == 9 {
            aus.push((Vec::new(), false));
            continue;
        }
        let Some(au) = aus.last_mut() else { continue };
        if matches!(ty, 7 | 8) {
            continue;
        }
        if ty == 5 {
            au.1 = true;
        }
        au.0.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        au.0.extend_from_slice(nal);
    }
    aus.retain(|a| !a.0.is_empty());
    (avcc, aus)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    assert_eq!(
        args.len(),
        3,
        "usage: moq_interop <annexb.h264> <ticket-out-file>"
    );
    let (avcc, aus) = annexb_to_avcc(&std::fs::read(&args[1]).unwrap());
    let codec = format!("avc1.{:02x}{:02x}{:02x}", avcc[1], avcc[2], avcc[3]);
    let hex: String = avcc.iter().map(|b| format!("{b:02x}")).collect();

    let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![ck.cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(ck.signing_key.serialize_der().into()),
    )
    .unwrap();
    let runtime = Runtime::external("https://localhost/moq".into(), "moq-transport-16").unwrap();
    let wt: Arc<dyn WtHandler> = Arc::new(Dispatch {
        moq: MoqWt::new(Arc::clone(&runtime), None).unwrap(),
    });
    let (_signal, watch) = tokio::sync::watch::channel(false);
    let socket = std::net::UdpSocket::bind("[::1]:0").unwrap();
    let socket = noq::Runtime::wrap_udp_socket(&noq::TokioRuntime, socket).unwrap();
    let endpoint = H3Endpoint::start(EndpointParts {
        socket,
        endpoint: noq::EndpointConfig::default(),
        incoming: (64, 4 * 1024 * 1024),
        tls: Arc::new(tls),
        runtime: tokio::runtime::Handle::current(),
        site: Arc::new(multiview_control::h3_site::H3Site::new(
            axum::Router::new(),
            watch,
        )),
        wt: Some(wt),
        limits: H3Limits::default(),
        peers: None,
        refuse_source: None,
        retry_above_handshakes: None,
        retry_counter: None,
    })
    .await
    .unwrap();
    let port = endpoint.local_addr().unwrap().port();

    // An engine-shaped subscribe lease: the same catalog shape as
    // `moq_outputs::metadata::prepare` (avc1 + hex avcC, no container field).
    let (fence, windows) = Fence::channel(8);
    let catalog = serde_json::json!({
        "video": {"renditions": {"video": {"codec": codec, "codedWidth": 320, "codedHeight": 180, "description": hex}}},
        "audio": {"renditions": {}}
    });
    let feed = Feed {
        generation: 1,
        catalog: serde_json::to_vec(&catalog).unwrap().into(),
        audio_tracks: vec![],
        windows,
        demand: Box::new(()),
    };
    let admission = runtime
        .admit(feed, Arc::clone(&fence), Duration::from_secs(60))
        .unwrap();
    let query = admission.url.split_once('?').unwrap().1.to_owned();
    std::fs::write(&args[2], format!("{port} {query}\n")).unwrap();
    println!("READY port={port} catalog={catalog}");
    let producer = Arc::clone(&fence);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_nanos(1_000_000_000 / 30));
        for index in 0u64.. {
            tick.tick().await;
            let (payload, key) = aus[index as usize % aus.len()].clone();
            let _ = producer.try_offer(AvWindow {
                video: Window {
                    generation: 1,
                    packets: vec![Packet {
                        payload: payload.into(),
                        pts_us: index * 1_000_000 / 30,
                        verified_rap: key,
                    }],
                },
                audio: Default::default(),
            });
        }
    });
    tokio::time::sleep(Duration::from_secs(55)).await;
    endpoint.shutdown().await;
}
