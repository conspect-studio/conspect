//! Interop probe (dev only, issue #1070): the engine's real HTTP/3 front-door
//! stack (`multiview_h3::H3Endpoint` + `MoqWt` over the real `Runtime::external`
//! lease path) on `[::1]`, reachable by a third-party `MoQ` client such as the
//! `moq-ffi` 0.4.x library the Android app ships.
//!
//! * `/moq/?ticket=…` — subscribe: an admitted lease publishing H.264 (avc1,
//!   length-prefixed, hang legacy container) exactly as the engine's `MoQ` output.
//! * `/moq/?probe-publish=1` — publish: the session is accepted with a
//!   subscriber origin; every announced broadcast, its `catalog.json` and the
//!   first frames of each catalog track are printed. This is NOT the ingest
//!   implementation, only a wire-level probe of what the client sends.
//!
//! Usage: `cargo run -p multiview-control --features moq-transport --example
//! moq_interop -- <annexb.h264> <ticket-out-file> [audio.adts]`; see `main`
//! for the `MOQ_INTEROP_*` environment. Prints `READY port=… cert_sha256=…`,
//! then one `PUBLISH-SUMMARY result=PASS|FAIL …` line per publish session.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    // reason: a dev-only wire probe parsing fixed test fixtures; a panic or
    // exit on malformed input is its report, and its byte maths is bounded
    // by the fixture (never shipped, never on the engine's data plane).
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::exit,
    clippy::format_collect,
    clippy::too_many_lines
)]

use std::{net::SocketAddr, sync::Arc, time::Duration};

use multiview_control::moq_startup::MoqWt;
use multiview_h3::{EndpointParts, H3Endpoint, H3Limits, WtHandler};
use multiview_moq::{
    av::AvWindow,
    provider::{Feed, Fence, Runtime},
    Packet, Window,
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

/// Per-session counters the publish probe prints as `PUBLISH-SUMMARY`.
#[derive(Default)]
struct Summary {
    video_frames: u64,
    idr: u64,
    idr_with_sps: u64,
    audio_frames: u64,
    aac_frames: u64,
    opus_frames: u64,
    empty_frames: u64,
    monotonic: bool,
    tracks: Vec<String>,
}

type Shared = Arc<std::sync::Mutex<Summary>>;

async fn probe_publisher(session: multiview_h3::WtSession, path: String, peer: SocketAddr) {
    println!(
        "PUBLISH session from {peer} target={} wt-protocol={:?}",
        path.split('?').next().unwrap_or_default(),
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
            println!("PUBLISH-SUMMARY result=FAIL reason=setup");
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
            println!("PUBLISH-SUMMARY result=FAIL reason=accept");
            return;
        }
    };
    println!("PUBLISH accepted version={}", moq.version());
    let driver = tokio::spawn(moq_net::time::run(driver));
    let summary: Shared = Arc::new(std::sync::Mutex::new(Summary {
        monotonic: true,
        ..Summary::default()
    }));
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
                let summary = Arc::clone(&summary);
                tasks.push(tokio::spawn(async move { dump_broadcast(consumer, prefix, summary).await }));
            }
            err = moq.closed() => { println!("PUBLISH session closed: {err}"); break; }
            () = tokio::time::sleep(Duration::from_secs(2)) => {
                let s = moq.stats();
                println!("PUBLISH server stats rtt={:?} recv_rate_bps={:?} bytes_received={:?} packets_lost={:?}",
                    s.rtt, s.estimated_recv_rate.map(moq_net::bandwidth::Rate::as_bps), s.bytes_received, s.packets_lost);
            }
        }
    }
    // Let in-flight frames already received drain into the counters.
    tokio::time::sleep(Duration::from_millis(200)).await;
    for t in tasks {
        t.abort();
    }
    driver.abort();
    let s = summary.lock().unwrap();
    let pass = s.video_frames > 0 && s.idr > 0 && s.idr == s.idr_with_sps && s.monotonic;
    println!(
        "PUBLISH-SUMMARY result={} video_frames={} idr={} idr_with_sps={} audio_frames={} aac_frames={} opus_frames={} empty_frames={} monotonic={} tracks={}",
        if pass { "PASS" } else { "FAIL" },
        s.video_frames, s.idr, s.idr_with_sps, s.audio_frames, s.aac_frames, s.opus_frames, s.empty_frames, s.monotonic,
        s.tracks.join(",")
    );
}

/// NAL unit types in one access unit, Annex-B (`avc3`) or 4-byte length-prefixed (`avc1`).
fn nal_types(payload: &[u8], annexb: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if annexb {
        let mut i = 0;
        while i + 3 < payload.len() {
            if payload[i] == 0 && payload[i + 1] == 0 && payload[i + 2] == 1 {
                out.push(payload[i + 3] & 0x1f);
                i += 3;
            } else {
                i += 1;
            }
        }
    } else {
        let mut i = 0;
        while i + 4 < payload.len() {
            let len = u32::from_be_bytes(payload[i..i + 4].try_into().unwrap()) as usize;
            out.push(payload[i + 4] & 0x1f);
            i += 4 + len;
        }
    }
    out
}

async fn dump_broadcast(consumer: moq_net::origin::Consumer, path: String, summary: Shared) {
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
                            names.push((
                                kind,
                                name.clone(),
                                cfg["codec"].as_str().unwrap_or_default().to_owned(),
                                cfg["description"].as_str().map(unhex).unwrap_or_default(),
                            ));
                        }
                    }
                }
            }
        }
    }
    for (kind, name, codec, description) in names {
        let broadcast = broadcast.clone();
        let path = path.clone();
        let summary = Arc::clone(&summary);
        summary
            .lock()
            .unwrap()
            .tracks
            .push(format!("{name}:{codec}"));
        tokio::spawn(async move {
            let Ok(track) = broadcast.track(&name) else {
                return;
            };
            let Ok(mut sub) = track.subscribe(None).await else {
                println!("TRACK {path}/{name}: subscribe failed");
                return;
            };
            let annexb = codec.starts_with("avc3");
            let mut dump = Dump::open(&path, &name, &codec, &description);
            let mut frames = 0u64;
            let mut last_ts: Option<u128> = None;
            let mut last_len = 0usize;
            loop {
                let Ok(Ok(Some(mut group))) =
                    tokio::time::timeout(Duration::from_secs(10), sub.recv_group()).await
                else {
                    println!("TRACK {path}/{name}: ended after {frames} frames");
                    return;
                };
                let mut index = 0;
                while let Ok(Ok(Some(frame))) =
                    tokio::time::timeout(Duration::from_secs(5), group.read_frame()).await
                {
                    let Ok(decoded) = hang::container::Frame::decode(frame.payload.clone()) else {
                        println!("FRAME {kind} {path}/{name} undecodable legacy container");
                        summary.lock().unwrap().monotonic = false;
                        continue;
                    };
                    let ts = decoded.timestamp.as_micros();
                    if decoded.payload.is_empty() {
                        // moq-mux ends a group with an empty frame stamped at
                        // the next group's start: a boundary marker, not media.
                        summary.lock().unwrap().empty_frames += 1;
                        continue;
                    }
                    if let Some(dump) = dump.as_mut() {
                        dump.write(&decoded.payload);
                    }
                    let mut s = summary.lock().unwrap();
                    if last_ts.is_some_and(|last| ts <= last) {
                        s.monotonic = false;
                        println!(
                            "FRAME {kind} {path}/{name} NON-MONOTONIC ts_us={ts} after {last_ts:?} group={} idx={index} len={} prev_len={last_len} nals={:?}",
                            group.sequence,
                            decoded.payload.len(),
                            nal_types(&decoded.payload, annexb)
                        );
                    }
                    last_ts = Some(ts);
                    last_len = decoded.payload.len();
                    if kind == "video" {
                        s.video_frames += 1;
                        let types = nal_types(&decoded.payload, annexb);
                        if types.contains(&5) {
                            s.idr += 1;
                            if annexb {
                                if types.contains(&7) && types.contains(&8) {
                                    s.idr_with_sps += 1;
                                }
                            } else {
                                // avc1: parameter sets travel in the catalog avcC.
                                s.idr_with_sps += 1;
                            }
                        }
                    } else {
                        s.audio_frames += 1;
                        if codec.starts_with("mp4a") {
                            s.aac_frames += 1;
                        } else if codec == "opus" {
                            s.opus_frames += 1;
                        }
                    }
                    drop(s);
                    if frames < 12 {
                        println!(
                            "FRAME {kind} {path}/{name} group={} idx={index} wire_len={} ts_us={ts} head={}",
                            group.sequence,
                            frame.payload.len(),
                            decoded.payload.iter().take(8).map(|b| format!("{b:02x}")).collect::<String>(),
                        );
                    }
                    index += 1;
                    frames += 1;
                }
            }
        });
    }
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .filter_map(|i| u8::from_str_radix(text.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

/// `MOQ_INTEROP_DUMP=<dir>`: what a publisher sends, re-wrapped so `ffmpeg`
/// reads it — video as Annex-B `<broadcast>.<track>.h264`, AAC as ADTS
/// `<broadcast>.<track>.aac`. Opus is not dumped (it would need an Ogg muxer).
enum Dump {
    Video {
        file: std::fs::File,
        annexb: bool,
        sets: Vec<u8>,
    },
    Aac {
        file: std::fs::File,
        header: [u8; 4],
    },
}

impl Dump {
    fn open(path: &str, track: &str, codec: &str, description: &[u8]) -> Option<Self> {
        let dir = std::env::var("MOQ_INTEROP_DUMP").ok()?;
        let track_stem = track.rsplit_once('.').map_or(track, |(stem, _)| stem);
        let stem: String = format!("{path}.{track_stem}")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let ext = if codec.starts_with("avc") {
            "h264"
        } else if codec.starts_with("mp4a") {
            "aac"
        } else {
            println!("DUMP {path}/{track}: codec {codec} not dumped");
            return None;
        };
        let file_path = std::path::Path::new(&dir).join(format!("{stem}.{ext}"));
        let file = std::fs::File::create(&file_path).ok()?;
        println!("DUMP {path}/{track} -> {}", file_path.display());
        if ext == "h264" {
            // avc1: SPS/PPS from the avcC description, in Annex-B form.
            let mut sets = Vec::new();
            if let Some(&count) = description.get(5) {
                let mut i = 6;
                for round in 0..2 {
                    let n = if round == 0 {
                        usize::from(count & 0x1f)
                    } else {
                        let n = description.get(i).copied().unwrap_or(0);
                        i += 1;
                        usize::from(n)
                    };
                    for _ in 0..n {
                        let Some(len) = description.get(i..i + 2) else {
                            break;
                        };
                        let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
                        let Some(nal) = description.get(i + 2..i + 2 + len) else {
                            break;
                        };
                        sets.extend_from_slice(&[0, 0, 0, 1]);
                        sets.extend_from_slice(nal);
                        i += 2 + len;
                    }
                }
            }
            Some(Self::Video {
                file,
                annexb: codec.starts_with("avc3"),
                sets,
            })
        } else {
            let asc = description;
            let profile = (asc.first()? >> 3).saturating_sub(1);
            let freq = ((asc.first()? & 7) << 1) | (asc.get(1)? >> 7);
            let channels = (asc.get(1)? >> 3) & 15;
            Some(Self::Aac {
                file,
                header: [
                    0xff,
                    0xf1,
                    (profile << 6) | (freq << 2) | (channels >> 2),
                    (channels & 3) << 6,
                ],
            })
        }
    }

    fn write(&mut self, payload: &[u8]) {
        use std::io::Write;
        match self {
            Self::Video {
                file, annexb: true, ..
            } => {
                let _ = file.write_all(payload);
            }
            Self::Video {
                file,
                annexb: false,
                sets,
            } => {
                let mut out = Vec::with_capacity(payload.len() + sets.len());
                let mut i = 0;
                let mut first = true;
                while i + 4 <= payload.len() {
                    let len = u32::from_be_bytes(payload[i..i + 4].try_into().unwrap()) as usize;
                    let Some(nal) = payload.get(i + 4..i + 4 + len) else {
                        break;
                    };
                    if first && nal.first().is_some_and(|b| b & 0x1f == 5) {
                        out.extend_from_slice(sets);
                    }
                    first = false;
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(nal);
                    i += 4 + len;
                }
                let _ = file.write_all(&out);
            }
            Self::Aac { file, header } => {
                let len = payload.len() + 7;
                let h = [
                    header[0],
                    header[1],
                    header[2],
                    header[3] | ((len >> 11) & 3) as u8,
                    ((len >> 3) & 0xff) as u8,
                    (((len & 7) << 5) as u8) | 0x1f,
                    0xfc,
                ];
                let _ = file.write_all(&h);
                let _ = file.write_all(payload);
            }
        }
    }
}

/// Raw AAC access units and the `AudioSpecificConfig` from an ADTS stream.
fn adts_frames(data: &[u8]) -> (Vec<u8>, u32, u16, Vec<Vec<u8>>) {
    let rates = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let mut i = 0;
    let mut out = Vec::new();
    let mut asc = Vec::new();
    let (mut rate, mut channels) = (48_000, 1);
    while i + 7 <= data.len() {
        assert!(data[i] == 0xff && data[i + 1] & 0xf0 == 0xf0, "not ADTS");
        let protection_absent = data[i + 1] & 1 == 1;
        let len = (usize::from(data[i + 3] & 3) << 11)
            | (usize::from(data[i + 4]) << 3)
            | usize::from(data[i + 5] >> 5);
        if asc.is_empty() {
            let profile = (data[i + 2] >> 6) + 1;
            let sf = (data[i + 2] >> 2) & 15;
            let ch = ((data[i + 2] & 1) << 2) | (data[i + 3] >> 6);
            rate = rates[usize::from(sf)];
            channels = u16::from(ch);
            asc = vec![(profile << 3) | (sf >> 1), ((sf & 1) << 7) | (ch << 3)];
        }
        let header = if protection_absent { 7 } else { 9 };
        out.push(data[i + header..i + len].to_vec());
        i += len;
    }
    (asc, rate, channels, out)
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
    let find = |ty: u8, name: &str| {
        nals.iter()
            .find(|n| n.first().is_some_and(|b| b & 0x1f == ty))
            .map_or_else(
                || {
                    eprintln!("probe input: no {name} NAL; encode with SPS/PPS in band (x264 repeat-headers=1)");
                    std::process::exit(2)
                },
                |n| n.to_vec(),
            )
    };
    let sps = find(7, "SPS");
    let pps = find(8, "PPS");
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
    if aus.is_empty() {
        eprintln!(
            "probe input: no access-unit delimiters (AUD, NAL type 9) found; \
             re-encode with AUDs (x264 `-x264-params aud=1`, or `-bsf:v h264_metadata=aud=insert`)"
        );
        std::process::exit(2);
    }
    if !aus.iter().any(|a| a.1) {
        eprintln!("probe input: no IDR access unit found; the engine gates on a keyframe");
        std::process::exit(2);
    }
    (avcc, aus)
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    assert!(
        (3..=4).contains(&args.len()),
        "usage: moq_interop <annexb.h264> <ticket-out-file> [audio.adts]\n\
         env: MOQ_INTEROP_BIND (default [::1]:0), MOQ_INTEROP_SIZE (WxH, default 320x180),\n\
         MOQ_INTEROP_SECS|_SECONDS (default 55), MOQ_INTEROP_TICKETS (1..=16, default 1),\n\
         MOQ_INTEROP_DUMP (dir: publish dumps)"
    );
    let env =
        |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
    let bind: SocketAddr = env("MOQ_INTEROP_BIND", "[::1]:0")
        .parse()
        .expect("MOQ_INTEROP_BIND");
    let (width, height) = {
        let size = env("MOQ_INTEROP_SIZE", "320x180");
        let (w, h) = size.split_once('x').expect("MOQ_INTEROP_SIZE is WxH");
        (w.parse::<u32>().unwrap(), h.parse::<u32>().unwrap())
    };
    let seconds: u64 = std::env::var("MOQ_INTEROP_SECS")
        .unwrap_or_else(|_| env("MOQ_INTEROP_SECONDS", "55"))
        .parse()
        .unwrap();
    let tickets: usize = env("MOQ_INTEROP_TICKETS", "1").parse().unwrap();
    assert!(
        (1..=16).contains(&tickets),
        "MOQ_INTEROP_TICKETS is 1..=16 (the runtime admission cap)"
    );
    let (avcc, aus) = annexb_to_avcc(&std::fs::read(&args[1]).unwrap());
    let codec = format!("avc1.{:02x}{:02x}{:02x}", avcc[1], avcc[2], avcc[3]);
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let audio = args
        .get(3)
        .map(|path| adts_frames(&std::fs::read(path).unwrap()));

    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    for ip in ["10.0.2.2", "127.0.0.1", "::1"] {
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(ip.parse().unwrap()));
    }
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    let fingerprint = {
        use sha2::Digest;
        hex(&sha2::Sha256::digest(cert.der()))
    };
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
    )
    .unwrap();
    let runtime = Runtime::external("https://localhost/moq".into(), "moq-transport-16").unwrap();
    let wt: Arc<dyn WtHandler> = Arc::new(Dispatch {
        moq: MoqWt::new(Arc::clone(&runtime), None).unwrap(),
    });
    let (_signal, watch) = tokio::sync::watch::channel(false);
    let socket = std::net::UdpSocket::bind(bind).unwrap();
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
    // `moq_outputs::metadata::prepare` (avc1 + hex avcC, no container field;
    // AAC-LC as `mp4a.40.2` + hex AudioSpecificConfig on track `audio`).
    let mut audio_json = serde_json::Map::new();
    if let Some((asc, rate, channels, _)) = &audio {
        audio_json.insert(
            "audio".into(),
            serde_json::json!({"codec": "mp4a.40.2", "sampleRate": rate, "numberOfChannels": channels, "description": hex(asc)}),
        );
    }
    let catalog = serde_json::json!({
        "video": {"renditions": {"video": {"codec": codec, "codedWidth": width, "codedHeight": height, "description": hex(&avcc)}}},
        "audio": {"renditions": audio_json}
    });
    let mut queries = Vec::new();
    let mut fences = Vec::new();
    for _ in 0..tickets {
        let (fence, windows) = Fence::channel(8);
        let feed = Feed {
            generation: 1,
            catalog: serde_json::to_vec(&catalog).unwrap().into(),
            audio_tracks: if audio.is_some() {
                vec!["audio".to_owned()]
            } else {
                vec![]
            },
            windows,
            demand: Box::new(()),
        };
        let admission = runtime
            .admit(feed, Arc::clone(&fence), Duration::from_secs(seconds + 5))
            .unwrap();
        queries.push(admission.url.split_once('?').unwrap().1.to_owned());
        fences.push(fence);
    }
    let lines: String = queries.iter().map(|q| format!("{port} {q}\n")).collect();
    std::fs::write(&args[2], lines).unwrap();
    println!("READY port={port} bind={bind} cert_sha256={fingerprint} tickets={tickets} catalog={catalog}");
    let aac: Vec<bytes::Bytes> = audio
        .map(|(_, _, _, frames)| frames.into_iter().map(bytes::Bytes::from).collect())
        .unwrap_or_default();
    let has_audio = !aac.is_empty();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_nanos(1_000_000_000 / 30));
        let mut audio_index = 0u64;
        // A probe that publishes until the process ends.
        let mut next_index = 0u64;
        loop {
            let index = next_index;
            next_index += 1;
            tick.tick().await;
            let (payload, key) = aus[index as usize % aus.len()].clone();
            let payload = bytes::Bytes::from(payload);
            let end = (index + 1) * 1_000_000 / 30;
            let mut audio_packets = Vec::new();
            // 1024 samples at 48 kHz per AAC access unit.
            while has_audio && audio_index * 1024 * 1_000_000 / 48_000 < end {
                audio_packets.push(Packet {
                    payload: aac[audio_index as usize % aac.len()].clone(),
                    pts_us: audio_index * 1024 * 1_000_000 / 48_000,
                    verified_rap: true,
                });
                audio_index += 1;
            }
            for fence in &fences {
                let mut audio = std::collections::BTreeMap::new();
                if has_audio {
                    audio.insert("audio".to_owned(), audio_packets.clone());
                }
                let _ = fence.try_offer(AvWindow {
                    video: Window {
                        generation: 1,
                        packets: vec![Packet {
                            payload: payload.clone(),
                            pts_us: index * 1_000_000 / 30,
                            verified_rap: key,
                        }],
                    },
                    audio,
                });
            }
        }
    });
    tokio::time::sleep(Duration::from_secs(seconds)).await;
    endpoint.shutdown().await;
}
