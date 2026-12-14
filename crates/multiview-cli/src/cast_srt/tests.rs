//! The cast SRT rung against the real libsrt (a libsrt CALLER is the client),
//! the real registry and a real H.264 elementary stream: valid MPEG-TS with
//! wire PTS equal to engine time; one-time selectors; the flood and slow
//! consumer cases of ADR-0114 decision 5.7 / 6 (invariants #1 and #10).
//! Skips only when libsrt is absent or below the 1.5.7 floor;
//! `MULTIVIEW_REQUIRE_LIBSRT_FLOOR=1` turns a skip into a failure.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr,
    clippy::indexing_slicing
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ffmpeg_next::codec::packet::{Flags, Packet};
use multiview_config::cast::CastSrtConfig;
use multiview_control::cast_srt::{derive_passphrase, stream_id_of, CastSrt, Registrar};
use multiview_control::cast_streams::identity::{CastAttachment, Clearance, OutputLabels};
use multiview_ffmpeg::{EncodedPacket, StreamKind};
use multiview_srt_sys::{SrtLib, SrtSocket, MIN_LISTENER_LIBSRT};

use super::*;
use crate::output_window_registry::{
    tests::binding, window_subscription_slot, OutputWindowRegistry, SubscriptionFactory,
};

const SAMPLE: &[u8] = include_bytes!("../../tests/data/cast_srt_sample.h264");

fn ready() -> bool {
    let must = std::env::var_os("MULTIVIEW_REQUIRE_LIBSRT_FLOOR").is_some_and(|v| v == "1");
    match SrtLib::shared() {
        Ok(lib) if lib.version() >= MIN_LISTENER_LIBSRT => true,
        other => {
            assert!(!must, "libsrt >= 1.5.7 must load here: {other:?}");
            eprintln!("SKIP: no libsrt >= 1.5.7");
            false
        }
    }
}

/// The Annex-B access units of [`SAMPLE`] (x264 with AUDs), key flag set on IDR.
fn access_units() -> Vec<(Vec<u8>, bool)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 5 < SAMPLE.len() {
        if SAMPLE[i..i + 4] == [0, 0, 0, 1] && SAMPLE[i + 4] & 0x1f == 9 {
            starts.push(i);
            i += 5;
        } else {
            i += 1;
        }
    }
    starts.push(SAMPLE.len());
    starts
        .windows(2)
        .map(|w| {
            let au = SAMPLE[w[0]..w[1]].to_vec();
            let mut key = false;
            let mut j = 0;
            while j + 4 < au.len() {
                if au[j..j + 3] == [0, 0, 1] && au[j + 3] & 0x1f == 5 {
                    key = true;
                }
                j += 1;
            }
            (au, key)
        })
        .collect()
}

fn packet(au: &[u8], key: bool, pts: i64) -> EncodedPacket {
    let mut raw = Packet::copy(au);
    raw.set_pts(Some(pts));
    raw.set_dts(Some(pts));
    if key {
        raw.set_flags(Flags::KEY);
    }
    EncodedPacket::from_packet(raw)
}

fn token() -> String {
    URL_SAFE_NO_PAD.encode((0..32u8).map(|i| i.wrapping_mul(7)).collect::<Vec<_>>())
}

struct Rig {
    rung: Arc<CliCastSrt>,
    registry: OutputWindowRegistry,
    _factory: Arc<SubscriptionFactory>,
    labels: Arc<OutputLabels>,
    port: u16,
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("[::1]:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn rig() -> Rig {
    rig_audio(0, false)
}

/// A rig whose output carries the program mix (when `program`) and `tracks`
/// discrete AAC tracks `t0..`, languages cycling eng/fra/deu/spa.
fn rig_audio(tracks: usize, program: bool) -> Rig {
    let mut b = binding("cast-1", 0);
    let mix = b.audio.remove(0);
    b.audio.clear();
    if program {
        let mut m = mix.clone();
        m.language = Some("en".into());
        m.title = Some("Program".into());
        b.audio.push(m);
    }
    for i in 0..tracks {
        let mut t = mix.clone();
        t.track = format!("t{i}");
        t.kind = StreamKind::AudioTrack(u16::try_from(i).unwrap());
        t.language = Some(["en", "fr", "de", "es"][i % 4].into());
        t.title = Some(format!("Track {i}"));
        b.audio.push(t);
    }
    b.video.coded_width = 320;
    b.video.coded_height = 180;
    let generation = b.config_generation;
    let (registry, factory) = OutputWindowRegistry::new(vec![b], generation).unwrap();
    let factory = Arc::new(factory);
    let slot = window_subscription_slot();
    slot.store(Some(Arc::clone(&factory)));
    let port = free_port();
    let rung = CliCastSrt::new(
        {
            let mut c = CastSrtConfig::default();
            c.enabled = true;
            c.port = port;
            c.latency_ms = 120;
            c
        },
        Some(slot),
    );
    rung.start().unwrap();
    let start = Instant::now();
    while !rung.running() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "listener did not start: {:?}",
            rung.last_error()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let labels = Arc::new(OutputLabels::new());
    labels.record(&Component::Video, 0, 77);
    if program {
        labels.record(&Component::Audio, 0, 78);
    }
    for i in 0..tracks {
        labels.record(
            &Component::Track(format!("t{i}")),
            0,
            100 + u64::try_from(i).unwrap(),
        );
    }
    labels.set_labelled_through(u64::MAX / 2);
    Rig {
        rung,
        registry,
        _factory: factory,
        labels,
        port,
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.rung.shutdown();
    }
}

fn attachment(r: &Rig, stream: &str) -> Arc<CastAttachment> {
    Arc::new(CastAttachment::new(
        stream,
        "cast-1",
        "srt",
        Arc::clone(&r.labels),
        Clearance::of(&r.labels.current()),
    ))
}

fn ok_register() -> Registrar {
    Arc::new(|_| true)
}

fn issue(r: &Rig, stream: &str, tok: &str) -> (String, Arc<CastAttachment>) {
    let a = attachment(r, stream);
    let offer = r
        .rung
        .issue("cast-1", tok, Arc::clone(&a), ok_register())
        .expect("offer");
    (offer.sid, a)
}

fn connect(r: &Rig, sid: &str, tok: &str) -> Result<SrtSocket, multiview_srt_sys::SrtError> {
    let pass = derive_passphrase(tok, sid).unwrap();
    SrtSocket::connect(
        format!("[::1]:{}", r.port).parse().unwrap(),
        &stream_id_of(sid),
        &pass,
        32,
        120,
        Duration::from_secs(3),
    )
}

/// Drive `n` access units (from AU `from`) into the registry, 40 ms apart in
/// engine PTS; returns the longest a single offer took.
fn drive(r: &mut Rig, aus: &[(Vec<u8>, bool)], from: usize, n: usize, realtime: bool) -> Duration {
    let mut worst = Duration::ZERO;
    for k in 0..n {
        let (au, key) = &aus[(from + k) % aus.len()];
        let pts = i64::try_from(from + k).unwrap();
        let t = Instant::now();
        r.registry.offer_complete(
            0,
            7,
            &[packet(au, *key, pts)],
            Duration::from_millis(40),
            Instant::now(),
        );
        r.registry.pump(Instant::now());
        worst = worst.max(t.elapsed());
        if realtime {
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    worst
}

fn spawn_reader(sock: SrtSocket, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 2048];
        while !stop.load(Ordering::SeqCst) {
            match sock.recv(&mut buf) {
                Ok(Some(n)) => out.extend_from_slice(&buf[..n]),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        out
    })
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// ADR-0114 slice 6 acceptance: a libsrt caller with the issued selector and
/// the derived passphrase receives valid MPEG-TS whose wire PTS is engine time.
#[test]
fn a_libsrt_caller_with_the_selector_receives_valid_ts_in_engine_time() {
    if !ready() {
        return;
    }
    let mut r = rig();
    let aus = access_units();
    assert!(aus.len() >= 90 && aus[0].1, "{} AUs", aus.len());
    let tok = token();
    let (sid, a) = issue(&r, "s1", &tok);
    let sock = connect(&r, &sid, &tok).expect("valid caller connects");
    let stop = Arc::new(AtomicBool::new(false));
    let reader = spawn_reader(sock, Arc::clone(&stop));
    wait("attached", || r.rung.session_totals().3 == 1);
    // Start late in the run (engine time 4 s = tick 100) at a keyframe: the
    // sample's keyframes are at AU 0, 25, 50, 75.
    for (k, (au, key)) in aus.iter().take(75).enumerate() {
        let pts = 100 + i64::try_from(k).unwrap();
        r.registry.offer_complete(
            0,
            7,
            &[packet(au, *key, pts)],
            Duration::from_millis(40),
            Instant::now(),
        );
        r.registry.pump(Instant::now());
        std::thread::sleep(Duration::from_millis(40));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(!a.is_fenced());
    stop.store(true, Ordering::SeqCst);
    let ts = reader.join().unwrap();
    assert!(ts.len() > 20_000, "{} bytes", ts.len());
    assert_eq!(ts.len() % 188, 0, "whole TS packets");
    assert!(ts.chunks(188).all(|p| p[0] == 0x47), "sync bytes");
    let path = std::env::temp_dir().join(format!("cast-srt-{}.ts", std::process::id()));
    std::fs::write(&path, &ts).unwrap();
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time,flags",
            "-of",
            "csv=p=0",
        ])
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let rows: Vec<(f64, bool)> = text
        .lines()
        .filter_map(|l| {
            let (t, f) = l.split_once(',')?;
            Some((t.parse().ok()?, f.contains('K')))
        })
        .collect();
    assert!(rows.len() >= 40, "decodable video packets: {text}");
    assert!(rows[0].1, "starts on a keyframe");
    // The first packet is a keyframe at or after tick 100 = 4.000 s; every
    // packet is 40 ms apart: wire PTS = engine time, no offset.
    assert!(rows[0].0 >= 4.0 - 1e-6, "first pts {}", rows[0].0);
    let first_tick = (rows[0].0 * 25.0).round();
    assert!(
        (rows[0].0 * 25.0 - first_tick).abs() < 0.01,
        "on the tick grid: {}",
        rows[0].0
    );
    for pair in rows.windows(2) {
        assert!(((pair[1].0 - pair[0].0) - 0.04).abs() < 1e-6, "{pair:?}");
    }
}

/// Decision 5.7 table: unknown, reused, expired selectors, a wrong passphrase
/// on a known selector, and a revoked token all get no media; a flood of
/// wrong-passphrase handshakes neither evicts nor disturbs a playing
/// attachment, and does not lock the valid receiver out.
#[test]
fn selectors_are_one_time_and_a_flood_neither_evicts_nor_locks_out() {
    if !ready() {
        return;
    }
    let mut r = rig();
    let aus = access_units();
    let tok = token();
    let (sid, a) = issue(&r, "s1", &tok);
    // Unknown selector: refused.
    assert!(connect(&r, "AAAAAAAAAAAAAAAAAAAAAA", &tok).is_err());
    // Right selector, wrong passphrase: refused, and the selector is NOT burned.
    let wrong = SrtSocket::connect(
        format!("[::1]:{}", r.port).parse().unwrap(),
        &stream_id_of(&sid),
        &derive_passphrase(&tok, "AAAAAAAAAAAAAAAAAAAAAA").unwrap(),
        32,
        120,
        Duration::from_secs(3),
    );
    assert!(wrong.is_err());
    let sock = connect(&r, &sid, &tok).expect("valid caller still connects after failures");
    let stop = Arc::new(AtomicBool::new(false));
    let reader = spawn_reader(sock, Arc::clone(&stop));
    wait("attached", || r.rung.session_totals().3 == 1);
    // The same selector again: consumed, refused.
    assert!(connect(&r, &sid, &tok).is_err(), "a selector is used once");
    // A flood of wrong-passphrase handshakes on a known (consumed) selector
    // and on a fresh pending one from the same source.
    let (sid2, a2) = issue(&r, "s2", &tok);
    let port = r.port;
    let flood: Vec<_> = (0..4)
        .map(|_| {
            let sid2 = sid2.clone();
            std::thread::spawn(move || {
                let mut refused = 0;
                for _ in 0..25 {
                    let res = SrtSocket::connect(
                        format!("[::1]:{port}").parse().unwrap(),
                        &stream_id_of(&sid2),
                        "wrong-passphrase-wrong-passphrase",
                        32,
                        120,
                        Duration::from_millis(400),
                    );
                    if res.is_err() {
                        refused += 1;
                    }
                }
                refused
            })
        })
        .collect();
    // The playing attachment keeps playing, gap free, while it runs.
    let before = r.rung.session_totals();
    for k in 0..50 {
        let (au, key) = &aus[k % aus.len()];
        r.registry.offer_complete(
            0,
            7,
            &[packet(au, *key, i64::try_from(k).unwrap())],
            Duration::from_millis(40),
            Instant::now(),
        );
        r.registry.pump(Instant::now());
        std::thread::sleep(Duration::from_millis(40));
    }
    let refused: u32 = flood.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(refused, 100, "every wrong-passphrase handshake refused");
    assert!(!a.is_fenced(), "the playing attachment was not touched");
    assert_eq!(
        r.rung.session_totals().0,
        before.0,
        "no overflow, no reconnect"
    );
    assert!(r.rung.session_totals().2 > before.2, "still written");
    // The pending selector of the second token survived the flood (no
    // per-selector lockout) and its valid caller attaches.
    assert!(!a2.is_fenced());
    let sock2 = connect(&r, &sid2, &tok).expect("valid receiver is not locked out");
    wait("second attached", || r.rung.session_totals().3 == 2);
    drop(sock2);
    stop.store(true, Ordering::SeqCst);
    let _ = reader.join();
    // A revoked token: the attachment is fenced before the connect; no media.
    let (sid3, a3) = issue(&r, "s3", &tok);
    a3.fence();
    assert!(
        connect(&r, &sid3, &tok).is_err(),
        "a revoked token gets nothing"
    );
}

/// Invariants #1 / #10: a consumer that connects and never reads, plus many
/// connects, never makes an offer wait, never grows a queue past its caps,
/// and the engine side recovers (session closed at the write deadline or the
/// attachment fenced) without ever blocking the producer.
#[test]
fn a_slow_consumer_and_many_connects_never_block_the_producer() {
    if !ready() {
        return;
    }
    let mut r = rig();
    // Inflate every access unit to ~200 KiB with trailing zero bytes (legal
    // Annex-B padding): 720 AUs are ~140 MB against an 8 MiB queue cap and a
    // 2 MiB libsrt send buffer, with a peer that never reads.
    let aus: Vec<(Vec<u8>, bool)> = access_units()
        .into_iter()
        .map(|(mut au, key)| {
            au.resize(200 * 1024, 0);
            (au, key)
        })
        .collect();
    let tok = token();
    let (sid, a) = issue(&r, "slow", &tok);
    // Connects and never reads.
    let sock = connect(&r, &sid, &tok).expect("connect");
    wait("attached", || r.rung.session_totals().3 == 1);
    // Many connects from this source: the budget answers, nothing waits.
    let port = r.port;
    let many: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(move || {
                (0..20)
                    .filter(|_| {
                        SrtSocket::connect(
                            format!("[::1]:{port}").parse().unwrap(),
                            &stream_id_of("BBBBBBBBBBBBBBBBBBBBBB"),
                            "some-passphrase-some-passphrase",
                            32,
                            120,
                            Duration::from_millis(300),
                        )
                        .is_err()
                    })
                    .count()
            })
        })
        .collect();
    // Push several times the stream's size as fast as possible (no pacing):
    // the slow consumer cannot keep up.
    let mut worst = Duration::ZERO;
    for round in 0..8 {
        worst = worst.max(drive(&mut r, &aus, round * 90, 90, false));
        let (_, bytes) = depth_of(&r);
        assert!(bytes <= QUEUE_BYTES, "queue bytes {bytes}");
    }
    // An unpaced burst can outrun the feed thread: the registry's two-window
    // hand-off then sheds it and nothing reaches the attachment. Keep offering,
    // paced so the feed takes the windows, until the fault really happened.
    let started = Instant::now();
    let mut next = 720;
    while r.rung.session_totals().0 == 0
        && !a.is_fenced()
        && started.elapsed() < Duration::from_secs(20)
    {
        worst = worst.max(drive(&mut r, &aus, next, 1, false));
        next += 1;
        std::thread::sleep(Duration::from_millis(8));
    }
    let refused: usize = many.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(refused, 160);
    assert!(
        worst < Duration::from_millis(250),
        "an offer took {worst:?}: the producer waited"
    );
    let (overflows, dropped, _, _) = r.rung.session_totals();
    eprintln!("slow consumer: worst offer {worst:?}, overflows {overflows}, dropped {dropped}");
    // The wedged caller ends at the write deadline or the peer-idle timeout;
    // the engine closes it by itself, the attachment is fenced, nothing leaks.
    // Either the queue overflowed (everything discarded, re-gated to a
    // keyframe) or libsrt ended the wedged connection; never unbounded.
    assert!(
        overflows > 0 || a.is_fenced() || r.rung.session_totals().3 == 0,
        "neither an overflow nor a close: overflows {overflows}"
    );
    drop(sock);
    // Dropping the caller ends the session once the writer next sends (a
    // write to a gone peer fails) or libsrt breaks the link (peer idle 5 s).
    for round in 0..40 {
        if r.rung.session_totals().3 == 0 || a.is_fenced() {
            break;
        }
        drive(&mut r, &aus, next + round * 30, 30, true);
    }
    wait("the session closed", || {
        r.rung.session_totals().3 == 0 || a.is_fenced()
    });
}

fn depth_of(r: &Rig) -> (usize, usize) {
    let feeds = r.rung.feeds();
    let mut total = (0, 0);
    for feed in feeds.values() {
        for s in &feed.sessions.lock().unwrap().list {
            let (p, b) = s.depth();
            total.0 += p;
            total.1 += b;
        }
    }
    total
}

/// The queue's three ceilings, deterministically (no network): packets,
/// bytes and age each discard everything queued and re-gate to a keyframe.
#[test]
fn the_attachment_queue_is_bounded_by_packets_bytes_and_age() {
    let labels = Arc::new(OutputLabels::new());
    let att = Arc::new(CastAttachment::new(
        "s",
        "cast-1",
        "srt",
        labels,
        Clearance::default(),
    ));
    let att2 = Arc::clone(&att);
    let key = |size: usize| packet(&vec![1u8; size], true, 0);
    let delta = |size: usize| packet(&vec![1u8; size], false, 1);
    assert!(matches!(key(1).kind(), StreamKind::Video));
    let now = Instant::now();
    // Not open: a delta is dropped, a keyframe opens.
    let s = Session::new(Arc::clone(&att));
    s.push(&delta(10), now);
    assert_eq!(s.depth(), (0, 0));
    s.push(&key(10), now);
    for _ in 0..QUEUE_PACKETS - 1 {
        s.push(&delta(10), now);
    }
    assert_eq!(s.depth().0, QUEUE_PACKETS);
    // The 513th packet: everything discarded, gate closed.
    s.push(&delta(10), now);
    assert_eq!(
        (s.depth(), s.overflows.load(Ordering::Relaxed)),
        ((0, 0), 1)
    );
    s.push(&delta(10), now);
    assert_eq!(s.depth().0, 0, "held until a keyframe");
    s.push(&key(10), now);
    assert_eq!(s.depth().0, 1);
    // Bytes: 8 MiB.
    let s = Session::new(Arc::clone(&att));
    s.push(&key(QUEUE_BYTES / 2), now);
    s.push(&delta(QUEUE_BYTES / 2), now);
    assert_eq!(s.depth().1, QUEUE_BYTES);
    s.push(&delta(1), now);
    assert_eq!((s.depth().0, s.overflows.load(Ordering::Relaxed)), (0, 1));
    // Age: 2 s.
    let s = Session::new(att);
    s.push(&key(10), now);
    s.push(&delta(10), now + QUEUE_AGE);
    assert_eq!(s.depth().0, 2, "at the ceiling still queued");
    s.push(&delta(10), now + QUEUE_AGE + Duration::from_millis(1));
    assert_eq!((s.depth().0, s.overflows.load(Ordering::Relaxed)), (0, 1));
    // A packet larger than the byte ceiling is never queued (and clears).
    let s = Session::new(Arc::clone(&att2));
    s.push(&key(10), now);
    s.push(&key(QUEUE_BYTES + 1), now);
    assert_eq!(
        (s.depth(), s.overflows.load(Ordering::Relaxed)),
        ((0, 0), 1)
    );
    // Age at dequeue: a packet that waited past the ceiling is not sent.
    let s = Session::new(Arc::clone(&att2));
    s.push(
        &key(10),
        Instant::now()
            .checked_sub(QUEUE_AGE + Duration::from_millis(50))
            .unwrap(),
    );
    let closer = Arc::clone(&s);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        closer.close();
    });
    assert!(
        s.pop().is_none(),
        "the stale packet is discarded, nothing is sent"
    );
    assert_eq!(s.overflows.load(Ordering::Relaxed), 1);
    // A push that finds the queue locked drops its packet and re-gates.
    let s = Session::new(Arc::clone(&att2));
    s.push(&key(10), now);
    {
        let _held = s.lock();
        s.push(&delta(10), now);
    }
    s.push(&delta(10), now);
    assert_eq!(s.depth().0, 0, "re-gated after contention");
    s.push(&key(10), now);
    assert_eq!(s.depth().0, 1);
    // A closed session takes nothing.
    s.close();
    let before = s.depth();
    s.push(&key(10), now);
    assert_eq!(s.depth(), before);
}

fn audio_packet(kind: StreamKind, pts: i64, size: usize) -> EncodedPacket {
    let mut raw = Packet::copy(&vec![0x21u8; size]);
    raw.set_pts(Some(pts));
    raw.set_dts(Some(pts));
    EncodedPacket::with_kind(raw, kind)
}

/// One window: the video AU plus one audio packet per stream (1/48 000 base,
/// PTS = tick * 1 920, which lies in `tick`).
fn offer_multi(
    r: &mut Rig,
    au: &[u8],
    key: bool,
    tick: i64,
    tracks: usize,
    program: bool,
    audio_size: usize,
) {
    let mut w = vec![packet(au, key, tick)];
    if program {
        w.push(audio_packet(StreamKind::Audio, tick * 1920, audio_size));
    }
    for i in 0..tracks {
        w.push(audio_packet(
            StreamKind::AudioTrack(u16::try_from(i).unwrap()),
            tick * 1920,
            audio_size,
        ));
    }
    r.registry
        .offer_complete(0, 7, &w, Duration::from_millis(40), Instant::now());
    r.registry.pump(Instant::now());
}

/// ADR-0114 multi-track: a libsrt caller receives MPEG-TS whose PMT lists the
/// program mix first and then every discrete track, each with its ISO-639
/// language, and every audio stream carries packets.
#[test]
fn a_libsrt_caller_sees_every_audio_track_with_language_tags() {
    if !ready() {
        return;
    }
    let mut r = rig_audio(6, true);
    let aus = access_units();
    let tok = token();
    let a = attachment(&r, "multi");
    let offer = r
        .rung
        .issue("cast-1", &tok, Arc::clone(&a), ok_register())
        .expect("offer");
    // The ladder answer carries the menu: Program first, then the tracks.
    assert_eq!(offer.tracks.len(), 7);
    assert_eq!(offer.tracks[0].name, "Program");
    assert_eq!(offer.tracks[0].language.as_deref(), Some("eng"));
    assert_eq!(offer.tracks[3].name, "Track 2");
    assert_eq!(offer.tracks[3].language.as_deref(), Some("deu"));
    let sock = connect(&r, &offer.sid, &tok).expect("connect");
    let stop = Arc::new(AtomicBool::new(false));
    let reader = spawn_reader(sock, Arc::clone(&stop));
    wait("attached", || r.rung.session_totals().3 == 1);
    for (k, (au, key)) in aus.iter().take(75).enumerate() {
        offer_multi(
            &mut r,
            au,
            *key,
            100 + i64::try_from(k).unwrap(),
            6,
            true,
            400,
        );
        std::thread::sleep(Duration::from_millis(40));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(!a.is_fenced());
    eprintln!("totals {:?}", r.rung.session_totals());
    stop.store(true, Ordering::SeqCst);
    let ts = reader.join().unwrap();
    eprintln!("ts bytes {}", ts.len());
    assert_eq!(ts.len() % 188, 0);
    let path = std::env::temp_dir().join(format!("cast-srt-multi-{}.ts", std::process::id()));
    std::fs::write(&path, &ts).unwrap();
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=index,codec_type,codec_name:stream_tags=language,title",
            "-of",
            "json",
        ])
        .arg(&path)
        .output()
        .unwrap();
    if std::env::var_os("KEEP_TS").is_some() {
        let _ = std::fs::copy(&path, "/tmp/multi-debug.ts");
    }
    let _ = std::fs::remove_file(&path);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let streams = json["streams"].as_array().unwrap();
    let audio: Vec<&serde_json::Value> = streams
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .collect();
    assert_eq!(audio.len(), 7, "{json}");
    let langs: Vec<&str> = audio
        .iter()
        .map(|s| s["tags"]["language"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(
        langs,
        ["eng", "eng", "fra", "deu", "spa", "eng", "fra"],
        "{json}"
    );
    // Every audio PID carries payload on the wire (counted at TS level: the
    // test payload is not decodable AAC, so a demuxer may drop it).
    let mut seen = std::collections::HashSet::new();
    for p in ts.chunks(188) {
        let pid = (u16::from(p[1] & 0x1f) << 8) | u16::from(p[2]);
        if (0x101..=0x107).contains(&pid) && p[1] & 0x40 != 0 {
            seen.insert(pid);
        }
    }
    assert_eq!(seen.len(), 7, "streams with packets: {seen:?}");
}

/// The cap: more audio streams than `MAX_SRT_AUDIO` is left out of the ladder.
#[test]
fn an_output_over_the_audio_cap_is_not_offered_srt() {
    if !ready() {
        return;
    }
    let r = rig_audio(MAX_SRT_AUDIO, true); // 9 streams
    assert!(!r.rung.available("cast-1"));
    let ok = rig_audio(MAX_SRT_AUDIO - 1, true); // exactly 8
    assert!(ok.rung.available("cast-1"));
}

/// Chaos (R3, invariants #1 and #10): all tracks, ~64 KiB audio packets and a
/// consumer that never reads. The producer's offers stay in milliseconds, the
/// queue never exceeds its byte or packet ceiling, and overflow re-gates.
#[test]
fn all_tracks_with_a_slow_consumer_never_block_and_stay_bounded() {
    if !ready() {
        return;
    }
    let mut r = rig_audio(6, true);
    let aus: Vec<(Vec<u8>, bool)> = access_units()
        .into_iter()
        .map(|(mut au, key)| {
            au.resize(100 * 1024, 0);
            (au, key)
        })
        .collect();
    let tok = token();
    let (sid, a) = issue(&r, "chaos", &tok);
    let sock = connect(&r, &sid, &tok).expect("connect");
    wait("attached", || r.rung.session_totals().3 == 1);
    let mut worst = Duration::ZERO;
    let ceiling = QUEUE_PACKETS + 6 * QUEUE_PACKETS_PER_EXTRA_AUDIO;
    for k in 0..720usize {
        let (au, key) = &aus[k % aus.len()];
        let t = Instant::now();
        offer_multi(
            &mut r,
            au,
            *key,
            i64::try_from(k).unwrap(),
            6,
            true,
            32 * 1024,
        );
        worst = worst.max(t.elapsed());
        let (n, bytes) = depth_of(&r);
        assert!(
            bytes <= QUEUE_BYTES && n <= ceiling,
            "queue {n} pkts {bytes} B"
        );
    }
    assert!(
        worst < Duration::from_millis(250),
        "an offer took {worst:?}"
    );
    let (overflows, _, _, _) = r.rung.session_totals();
    assert!(
        overflows > 0 || a.is_fenced() || r.rung.session_totals().3 == 0,
        "neither overflow nor close"
    );
    drop(sock);
}

/// Decision 4.6 on the real listener: a wrong passphrase followed by a success
/// is one failure, and an authenticated connection the engine refuses is one.
#[test]
fn each_failed_connect_attempt_is_counted_on_the_real_listener() {
    if !ready() {
        return;
    }
    let r = rig();
    let failures = || r.rung.connect_failures("cast-1");
    let tok = token();
    let (first, _) = issue(&r, "s", &tok);
    let other = URL_SAFE_NO_PAD.encode([9u8; 32]);
    assert!(connect(&r, &first, &other).is_err(), "wrong passphrase");
    assert_eq!(failures(), 0, "still pending: it may yet connect");
    let (second, _) = issue(&r, "s", &tok);
    assert_eq!(failures(), 1, "the replaced attempt never connected");
    let sock = connect(&r, &second, &tok).expect("connect");
    wait("attached", || r.rung.session_totals().3 == 1);
    assert_eq!(failures(), 1, "a success is not a failure");
    drop(sock);
    let a = attachment(&r, "refused");
    let offer = r
        .rung
        .issue("cast-1", &tok, a, Arc::new(|_| false))
        .expect("offer");
    let _refused = connect(&r, &offer.sid, &tok);
    wait("the refusal is counted", || failures() == 2);
}

/// Why a send failed is recorded apart: a caller that goes away is not a
/// write-deadline close. The negative control of the deadline assertion of the
/// 60 s stalled-reader soak.
#[test]
fn a_caller_that_leaves_is_not_counted_as_a_write_deadline() {
    if !ready() {
        return;
    }
    let mut r = rig();
    let aus = access_units();
    let tok = token();
    let (sid, _) = issue(&r, "gone", &tok);
    let sock = connect(&r, &sid, &tok).expect("connect");
    wait("attached", || r.rung.session_totals().3 == 1);
    drive(&mut r, &aus, 0, 30, true);
    drop(sock);
    let stats = r.rung.stats();
    let mut next = 30;
    let started = Instant::now();
    while r.rung.session_totals().3 != 0 {
        assert!(started.elapsed() < Duration::from_secs(20), "never ended");
        drive(&mut r, &aus, next, 10, true);
        next += 10;
    }
    assert_eq!(stats.write_deadline_closes.load(Ordering::Acquire), 0);
    assert_eq!(stats.write_broken_closes.load(Ordering::Acquire), 1);
}

#[cfg(target_os = "linux")]
/// Decision 6's absolute memory bound.
const RSS_BOUND: u64 = 16 * 1024 * 1024;
#[cfg(target_os = "linux")]
/// Set in the child process that runs a memory measurement alone.
const RSS_CHILD: &str = "MULTIVIEW_CAST_SRT_RSS_CHILD";

#[cfg(target_os = "linux")]
fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kib| kib * 1024)
}

#[cfg(target_os = "linux")]
/// Run the test `name` alone in a fresh process, so no other test's heap is in
/// its RSS. `true`: this is that child and must do the measurement.
fn alone_in_a_process(name: &str) -> bool {
    if std::env::var_os(RSS_CHILD).is_some() {
        return true;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env(RSS_CHILD, "1")
        .status()
        .unwrap();
    assert!(status.success(), "the measuring process failed: {status}");
    false
}

#[cfg(target_os = "linux")]
/// One viewer: connect, read `play`, stop reading for `stall` while the
/// producer keeps offering in real time, then close. Returns the bytes read.
fn viewer(
    r: &mut Rig,
    aus: &[(Vec<u8>, bool)],
    next: &mut usize,
    play: usize,
    stall: usize,
) -> usize {
    let tok = token();
    let (sid, a) = issue(r, "rss", &tok);
    let sock = SrtSocket::connect_stallable(
        format!("[::1]:{}", r.port).parse().unwrap(),
        &stream_id_of(&sid),
        &derive_passphrase(&tok, &sid).unwrap(),
        32,
        120,
        Duration::from_secs(3),
        64 * 1024,
    )
    .expect("connect");
    wait("attached", || r.rung.session_totals().3 == 1);
    let reading = Arc::new(AtomicBool::new(true));
    let on = Arc::clone(&reading);
    let reader = std::thread::spawn(move || {
        let (mut total, mut buf) = (0, [0_u8; 1500]);
        while on.load(Ordering::Acquire) {
            match sock.recv(&mut buf) {
                Ok(n) => total += n.unwrap_or(0),
                Err(_) => break,
            }
        }
        (total, sock)
    });
    drive(r, aus, *next, play, true);
    reading.store(false, Ordering::Release);
    let (total, sock) = reader.join().unwrap();
    *next += play;
    drive(r, aus, *next, stall, true);
    *next += stall;
    drop(sock);
    a.fence();
    wait("the session is gone", || r.rung.session_totals().3 == 0);
    total
}

#[cfg(target_os = "linux")]
/// ADR-0114 decision 6, "viewer stops reading", memory, SRT: the listener,
/// feed and writer alone in their process. After a warm-up viewer (which
/// allocates what a first connection allocates once), a viewer plays, stops
/// reading for 60 s and leaves, a second one plays, and the resident set is
/// within 16 MiB of its value before them. Absolute: nothing is added for
/// growth seen elsewhere.
#[test]
fn a_stalled_readers_memory_returns_within_16_mib() {
    if !ready()
        || !alone_in_a_process("cast_srt::tests::a_stalled_readers_memory_returns_within_16_mib")
    {
        return;
    }
    let mut r = rig();
    // 40 KiB access units: about 8 Mbit/s at 25 frames a second.
    let aus: Vec<(Vec<u8>, bool)> = access_units()
        .into_iter()
        .map(|(mut au, key)| {
            au.resize(40 * 1024, 0);
            (au, key)
        })
        .collect();
    let mut next = 0;
    viewer(&mut r, &aus, &mut next, 75, 250);
    std::thread::sleep(Duration::from_secs(2));
    let before = rss_bytes();
    let stats = r.rung.stats();
    let closes = stats.write_deadline_closes.load(Ordering::Acquire);
    let played = viewer(&mut r, &aus, &mut next, 150, 60 * 25);
    assert_eq!(
        stats.write_deadline_closes.load(Ordering::Acquire),
        closes + 1,
        "the stalled session ended on its write deadline"
    );
    let resumed = viewer(&mut r, &aus, &mut next, 125, 0);
    std::thread::sleep(Duration::from_secs(2));
    let after = rss_bytes();
    eprintln!(
        "cast srt rss: before {} KiB, after {} KiB, read {played} then {resumed} bytes",
        before / 1024,
        after / 1024
    );
    assert!(
        played > 1_000_000 && resumed > 1_000_000,
        "{played} {resumed}"
    );
    assert!(before > 0, "RSS is readable");
    assert!(
        after.saturating_sub(before) <= RSS_BOUND,
        "RSS grew {} KiB",
        (after - before) / 1024
    );
}

#[cfg(target_os = "linux")]
/// The negative control of the bound above: the same measurement sees 32 MiB of
/// access units still held after their session ended.
#[test]
fn the_memory_bound_sees_packets_retained_past_their_session() {
    if !alone_in_a_process(
        "cast_srt::tests::the_memory_bound_sees_packets_retained_past_their_session",
    ) {
        return;
    }
    let au = vec![1_u8; 40 * 1024];
    let before = rss_bytes();
    let retained: Vec<EncodedPacket> = (0..820).map(|k| packet(&au, false, k)).collect();
    let after = rss_bytes();
    assert!(
        after.saturating_sub(before) > RSS_BOUND,
        "a leak this large must break the bound: {before} -> {after}"
    );
    drop(retained);
}
