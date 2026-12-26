//! Receiver evidence for `MoQ` ingest: the REAL ingest path with a
//! per-second, parseable record of what was decoded.
//!
//! Linked, not mocked: the control plane's lease routes
//! (`POST/GET/DELETE /api/v1/sources/{id}/moq-publish`, the source-token
//! credential), `MoqWt` on a real HTTP/3 `H3Endpoint`
//! (`/moq/ingest/{id}?ticket=`), the `IngestHub`, and the engine's
//! `drive_moq` decode loop (H.264 → upright/contained tile, Opus/AAC → the
//! source's `AudioStore`). What is not here: the compositor and outputs.
//!
//! Environment (all optional):
//! * `MOQ_RECEIVER_BIND`: QUIC bind, default `[::]:4443` (an emulator reaches
//!   the host at `10.0.2.2`).
//! * `MOQ_RECEIVER_HTTP`: lease-route bind (plain HTTP), default `[::]:4445`.
//! * `MOQ_RECEIVER_HTTPS`: lease-route bind over TLS with the SAME
//!   certificate as QUIC (the `cert_sha256` in `READY`), default `[::]:4446`;
//!   `off` disables it. For a client that refuses cleartext (Android): pin
//!   that hash. TLS is terminated here and piped to the plain listener, so
//!   the routes are byte-for-byte the same.
//! * `MOQ_RECEIVER_HOST`: the host name or IP leases point at (default
//!   `localhost`; an emulator wants `10.0.2.2`). Also a certificate SAN.
//! * `MOQ_RECEIVER_SOURCES`: comma-separated source ids, default `phone`.
//! * `MOQ_RECEIVER_TOKEN`: the sources' publish token, default `dev-token`.
//! * `MOQ_RECEIVER_SECS`: exit after this many seconds (default: run forever).
//! * `MOQ_RECEIVER_SNAPSHOT_DIR`: once per second and source with a decoded
//!   picture that second, write the tile's current picture (after catalog
//!   rotation: the upright, contained 1280x720 tile the engine composites)
//!   as `<dir>/<source>-<n>.y4m`, one 640x360 4:2:0 frame (~346 KB; every
//!   second pixel). The newest [`SNAPSHOTS_KEPT`] per source are kept; older
//!   ones are deleted. Each write prints
//!   `RECV-SNAPSHOT unix_ms=<ms> source=<id> session=<n> file=<path>`.
//!
//! Output (stdout, one record per line, `key=value`, no spaces in values):
//! ```text
//! READY http=<addr> quic=<addr> cert_sha256=<hex> sources=<ids> token=<token>
//! RECV-SESSION source=<id> session=<n> lease=<id> open unix_ms=<ms>
//! RECV-SECOND unix_ms=<ms> source=<id> session=<n> video=<frames> audio=<blocks> idr=<n> bytes=<n> last_media_ms=<ms|-> longest_gap_ms=<ms> state=<..> degraded=<..|-> video_groups_skipped=<n> video_units_skipped=<n> audio_groups_skipped=<n> audio_units_skipped=<n> audio_reanchors=<n> audio_late_discarded_ms=<ms>
//! RECV-SESSION source=<id> session=<n> lease=<id> close unix_ms=<ms> reason=<end_reason> reserved_ms=<ms|->
//! ```
//! `RECV-SECOND` counts are per wall-clock second (decoded pictures, decoded
//! audio blocks, IDR access units in, encoded bytes in). It is printed for
//! every second a session is open, zero rows included, so a gap is visible.
//! `longest_gap_ms` is the session's longest stretch without decoded media
//! so far. The `*_skipped` counters are cumulative for the session: groups
//! (and the units inside them) that arrived too late to use, abandoned by
//! the transport or by the reorder budget (lead + 100 ms). A unit missing
//! from the per-second counts but not counted here was never sent.
//! `audio_reanchors` (the first anchor included) and
//! `audio_late_discarded_ms` (audio that arrived behind the programme: a
//! stall longer than the lead) are cumulative too.
//! Run: `cargo run -p multiview-cli --features moq-output --example
//! moq_ingest_receiver`.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines
)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use multiview_control::moq_startup::MoqWt;
use multiview_h3::{EndpointParts, H3Endpoint, H3Limits, WtHandler};
use multiview_moq::ingest::{IngestHub, SourcePolicy};
use tokio_rustls::rustls;

/// Snapshots kept per source (the oldest is deleted).
const SNAPSHOTS_KEPT: u64 = 30;

/// One NV12 tile as a single-frame Y4M (`C420jpeg`), halved in both
/// directions by taking every second sample.
fn y4m(tile: &multiview_compositor::pipeline::Nv12Image) -> Vec<u8> {
    let size = |n: u32| usize::try_from(n).unwrap_or(0);
    let (w, h) = (size(tile.width()), size(tile.height()));
    let (ow, oh) = (w / 2, h / 2);
    let (cw, ch) = (ow.div_ceil(2), oh.div_ceil(2));
    let mut out = format!("YUV4MPEG2 W{ow} H{oh} F1:1 Ip A1:1 C420jpeg\nFRAME\n").into_bytes();
    let y = tile.y_plane();
    for row in 0..oh {
        out.extend((0..ow).map(|x| y.get((2 * row) * w + 2 * x).copied().unwrap_or(16)));
    }
    // NV12 chroma is (w/2)x(h/2) interleaved Cb,Cr; the halved picture's
    // chroma takes every second sample of it.
    let uv = tile.uv_plane();
    let cstride = w.div_ceil(2) * 2;
    for plane in 0..2 {
        for row in 0..ch {
            out.extend((0..cw).map(|x| {
                uv.get((2 * row) * cstride + (2 * x) * 2 + plane)
                    .copied()
                    .unwrap_or(128)
            }));
        }
    }
    out
}

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// A control plane with no API keys: only each source's publish token
/// leases. The command receiver is returned so the bus stays open.
fn app_state() -> (
    multiview_control::AppState,
    multiview_control::CommandReceiver,
) {
    let engine = Arc::new(multiview_engine::EnginePublisher::<
        multiview_control::EngineStateSnapshot,
        multiview_events::Event,
    >::new(64));
    let (tx, rx) = multiview_control::command_bus(4);
    let pepper = format!("receiver-{}", unix_ms()).into_bytes();
    let state = multiview_control::AppState::new(
        engine,
        tx,
        Arc::new(multiview_control::InMemoryRepository::new()),
        Arc::new(multiview_control::ApiKeyStore::new(pepper)),
    );
    (state, rx)
}

/// Accept TLS on `listener` and pipe each connection's plaintext to the
/// lease routes at `plain` (loopback). Example-only: the routes then see a
/// loopback peer, so per-IP limits count every HTTPS client as one.
async fn terminate_tls(
    listener: tokio::net::TcpListener,
    tls: Arc<rustls::ServerConfig>,
    plain: SocketAddr,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    let upstream = SocketAddr::new(
        if plain.is_ipv6() {
            std::net::Ipv6Addr::LOCALHOST.into()
        } else {
            std::net::Ipv4Addr::LOCALHOST.into()
        },
        plain.port(),
    );
    loop {
        let Ok((tcp, _)) = listener.accept().await else {
            continue;
        };
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let handshake =
                tokio::time::timeout(Duration::from_secs(10), acceptor.accept(tcp)).await;
            let Ok(Ok(mut tls)) = handshake else {
                return;
            };
            let Ok(mut inner) = tokio::net::TcpStream::connect(upstream).await else {
                return;
            };
            let _ = tokio::io::copy_bidirectional(&mut tls, &mut inner).await;
        });
    }
}

struct Tracker {
    source: String,
    session: u64,
    lease: String,
    last: multiview_moq::ingest::IngestCounters,
    status: Arc<multiview_moq::ingest::IngestStatus>,
    last_media_unix_ms: u64,
    opened_unix_ms: u64,
    longest_gap_ms: u64,
}

#[tokio::main]
async fn main() {
    let quic_bind: SocketAddr = env("MOQ_RECEIVER_BIND", "[::]:4443")
        .parse()
        .expect("MOQ_RECEIVER_BIND");
    let http_bind: SocketAddr = env("MOQ_RECEIVER_HTTP", "[::]:4445")
        .parse()
        .expect("MOQ_RECEIVER_HTTP");
    let host = env("MOQ_RECEIVER_HOST", "localhost");
    let token = env("MOQ_RECEIVER_TOKEN", "dev-token");
    let sources: Vec<String> = env("MOQ_RECEIVER_SOURCES", "phone")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let tls_lease_bind = env("MOQ_RECEIVER_HTTPS", "[::]:4446");
    let secs: Option<u64> = std::env::var("MOQ_RECEIVER_SECS")
        .ok()
        .and_then(|s| s.parse().ok());

    // Certificate: ECDSA P-256, ≤ 14 days (WebTransport hash pinning).
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    for ip in ["::1", "127.0.0.1", "10.0.2.2"] {
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(ip.parse().unwrap()));
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(host.parse().unwrap()));
    } else if host != "localhost" {
        params
            .subject_alt_names
            .push(rcgen::SanType::DnsName(host.clone().try_into().unwrap()));
    }
    let now = SystemTime::now();
    params.not_before = (now - Duration::from_secs(3600)).into();
    params.not_after = (now + Duration::from_secs(10 * 86_400)).into();
    let cert = params.self_signed(&key).unwrap();
    let fingerprint = {
        use sha2::Digest;
        hex(&sha2::Sha256::digest(cert.der()))
    };
    let server_tls = || {
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .unwrap()
    };
    let tls = server_tls();
    let mut lease_tls = server_tls();
    lease_tls.alpn_protocols = vec![b"http/1.1".to_vec()];

    let hub = Arc::new(IngestHub::new(
        sources
            .iter()
            .map(|id| (id.clone(), SourcePolicy { audio: true }))
            .collect(),
    ));
    let protocol = "moq-transport-16";
    let runtime = multiview_moq::provider::Runtime::external(
        format!("https://{host}:{}/moq", quic_bind.port()),
        protocol,
    )
    .unwrap();
    let wt: Arc<dyn WtHandler> = Arc::new(
        MoqWt::new(runtime, None)
            .unwrap()
            .with_ingest(Arc::clone(&hub), None),
    );
    let socket = std::net::UdpSocket::bind(quic_bind).expect("bind QUIC");
    let socket = noq::Runtime::wrap_udp_socket(&noq::TokioRuntime, socket).unwrap();
    let (_signal, watch) = tokio::sync::watch::channel(false);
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
    .expect("start the HTTP/3 endpoint");
    let quic_addr = endpoint.local_addr().unwrap();

    let wiring = multiview_control::moq_publish::MoqIngest::new(
        Arc::clone(&hub),
        &format!("https://{host}:{}/moq", quic_addr.port()),
        protocol,
        sources
            .iter()
            .map(|id| (id.clone(), token.clone()))
            .collect(),
    );
    let (state, _commands) = app_state();
    let router = multiview_control::router(state.with_moq_ingest(wiring));
    let listener = tokio::net::TcpListener::bind(http_bind)
        .await
        .expect("bind HTTP");
    let http_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });

    // The engine's decode loop, one thread per source, into real stores.
    let stop = Arc::new(AtomicBool::new(false));
    let mut stores = HashMap::new();
    for id in &sources {
        let store = multiview_cli::source_rails::empty_store(id);
        let sound = Arc::new(multiview_audio::store::AudioStore::new(
            multiview_audio::format::AudioFormat::new(
                multiview_audio::format::AudioFormat::CANONICAL_RATE,
                multiview_audio::format::ChannelLayout::Stereo,
            ),
            48_000 * 2,
        ));
        stores.insert(id.clone(), (Arc::clone(&store), Arc::clone(&sound)));
        let (hub, stop, id) = (Arc::clone(&hub), Arc::clone(&stop), id.clone());
        std::thread::Builder::new()
            .name(format!("moq-ingest-{id}"))
            .spawn(move || {
                multiview_cli::moq_ingest::drive_moq(
                    &multiview_cli::moq_ingest::MoqDrive {
                        id: &id,
                        hub: Some(&hub),
                        audio: Some(&sound),
                        store: &store,
                        tile_w: 1280,
                        tile_h: 720,
                        cadence: multiview_core::time::Rational::new(30, 1),
                        lifecycle: 1,
                        output_origin: None,
                    },
                    &stop,
                );
            })
            .unwrap();
    }

    let tls_lease_addr = if tls_lease_bind == "off" {
        None
    } else {
        let bind: SocketAddr = tls_lease_bind.parse().expect("MOQ_RECEIVER_HTTPS");
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .expect("bind HTTPS");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(terminate_tls(listener, Arc::new(lease_tls), http_addr));
        Some(addr)
    };
    let tls_lease_shown = tls_lease_addr.map_or("off".to_owned(), |a| a.to_string());
    println!(
        "READY https={tls_lease_shown} http={http_addr} quic={quic_addr} host={host} cert_sha256={fingerprint} sources={} token={token}",
        sources.join(",")
    );
    eprintln!(
        "lease: curl -X POST -H 'Authorization: Bearer {token}' http://{host}:{}/api/v1/sources/{}/moq-publish",
        http_addr.port(),
        sources.first().map_or("phone", String::as_str)
    );

    let started = tokio::time::Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tracked: HashMap<String, Tracker> = HashMap::new();
    let mut sessions: HashMap<String, u64> = HashMap::new();
    let snapshot_dir = std::env::var_os("MOQ_RECEIVER_SNAPSHOT_DIR").map(std::path::PathBuf::from);
    if let Some(dir) = &snapshot_dir {
        std::fs::create_dir_all(dir).expect("MOQ_RECEIVER_SNAPSHOT_DIR");
    }
    let mut snapshots: HashMap<String, u64> = HashMap::new();
    loop {
        tick.tick().await;
        let now_ms = unix_ms();
        for id in &sources {
            let live = hub.live(id);
            let same = matches!((&live, tracked.get(id)), (Some((lease, _, _)), Some(t)) if *lease == t.lease);
            if let Some(t) = if same { None } else { tracked.remove(id) } {
                let status = hub.status(id, &t.lease);
                println!(
                    "RECV-SESSION source={id} session={} lease={} close unix_ms={now_ms} reason={} reserved_ms={}",
                    t.session,
                    t.lease,
                    status
                        .as_ref()
                        .and_then(|s| s.end_reason)
                        .map_or("unknown", multiview_moq::ingest::EndReason::as_str),
                    status
                        .and_then(|s| s.reserved_ms)
                        .map_or("-".to_owned(), |ms| ms.to_string()),
                );
            }
            if let Some((lease, _, status)) = live.filter(|_| !tracked.contains_key(id)) {
                let n = sessions.entry(id.clone()).or_default();
                *n += 1;
                println!(
                    "RECV-SESSION source={id} session={n} lease={lease} open unix_ms={now_ms}"
                );
                tracked.insert(
                    id.clone(),
                    Tracker {
                        source: id.clone(),
                        session: *n,
                        lease,
                        last: status.counters(),
                        status,
                        last_media_unix_ms: 0,
                        opened_unix_ms: now_ms,
                        longest_gap_ms: 0,
                    },
                );
            }
            let Some(t) = tracked.get_mut(id) else {
                continue;
            };
            let c = t.status.counters();
            let (video, audio) = (
                c.video_frames - t.last.video_frames,
                c.audio_frames - t.last.audio_frames,
            );
            let (idr, bytes) = (c.idr_frames - t.last.idr_frames, c.bytes - t.last.bytes);
            t.last = c;
            if video + audio > 0 {
                t.last_media_unix_ms = now_ms;
            }
            let since = if t.last_media_unix_ms == 0 {
                t.opened_unix_ms
            } else {
                t.last_media_unix_ms
            };
            t.longest_gap_ms = t.longest_gap_ms.max(now_ms.saturating_sub(since));
            if let (Some(dir), true) = (&snapshot_dir, video > 0) {
                if let Some(tile) = stores.get(id).and_then(|(store, _)| store.slot().load()) {
                    let n = snapshots.entry(id.clone()).or_default();
                    let file = dir.join(format!("{id}-{n:06}.y4m"));
                    if std::fs::write(&file, y4m(&tile)).is_ok() {
                        println!(
                            "RECV-SNAPSHOT unix_ms={now_ms} source={id} session={} file={}",
                            t.session,
                            file.display()
                        );
                    }
                    if let Some(old) = n.checked_sub(SNAPSHOTS_KEPT) {
                        let _ = std::fs::remove_file(dir.join(format!("{id}-{old:06}.y4m")));
                    }
                    *n += 1;
                }
            }
            let vloss = t.status.loss(multiview_moq::ingest::UnitKind::Video).get();
            let aloss = t.status.loss(multiview_moq::ingest::UnitKind::Audio).get();
            let status = hub.status(&t.source, &t.lease);
            println!(
                "RECV-SECOND unix_ms={now_ms} source={id} session={} video={video} audio={audio} idr={idr} bytes={bytes} last_media_ms={} longest_gap_ms={} state={} degraded={} video_groups_skipped={} video_units_skipped={} audio_groups_skipped={} audio_units_skipped={} audio_reanchors={} audio_late_discarded_ms={}",
                t.session,
                status
                    .as_ref()
                    .and_then(|s| s.last_media_ms_ago)
                    .map_or("-".to_owned(), |ms| ms.to_string()),
                t.longest_gap_ms,
                status.as_ref().map_or("unknown", |s| s.state.as_str()),
                status
                    .as_ref()
                    .and_then(|s| s.degraded)
                    .map_or("-", multiview_moq::ingest::Degradation::as_str),
                vloss.groups_skipped,
                vloss.units_skipped,
                aloss.groups_skipped,
                aloss.units_skipped,
                c.audio_reanchors,
                c.audio_late_discarded_ms,
            );
        }
        if secs.is_some_and(|s| started.elapsed() >= Duration::from_secs(s)) {
            break;
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Release);
    hub.shutdown();
    let _ = stores;
    drop(endpoint);
}

#[cfg(test)]
mod tests {
    /// The snapshot is a valid single-frame Y4M of half the tile, and its
    /// samples are the tile's (a top-white / bottom-black tile stays so).
    #[test]
    fn a_snapshot_is_a_halved_y4m_of_the_tile() {
        let color = multiview_core::color::ColorInfo::default();
        let mut tile =
            multiview_compositor::pipeline::Nv12Image::solid(1280, 720, 16, 128, 128, color)
                .unwrap();
        tile.planes_mut().0[..1280 * 360].fill(235);
        let bytes = super::y4m(&tile);
        let header = b"YUV4MPEG2 W640 H360 F1:1 Ip A1:1 C420jpeg\nFRAME\n";
        assert!(bytes.starts_with(header));
        let body = &bytes[header.len()..];
        assert_eq!(body.len(), 640 * 360 * 3 / 2, "one 4:2:0 frame, ~346 KB");
        assert_eq!(body[10 * 640 + 5], 235, "top stays white");
        assert_eq!(body[300 * 640 + 5], 16, "bottom stays black");
        assert!(
            body[640 * 360..].iter().all(|c| *c == 128),
            "neutral chroma"
        );
    }
}
