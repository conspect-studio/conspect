//! ADR-0114 decision 6, "Engine: viewer stops reading", SRT: the real
//! pipeline (libx264 + AAC, the real clock and bake consumer), the real
//! control plane (create and ladder routes), the real cast SRT listener and a
//! real libsrt caller.
//!
//! Needs libsrt 1.5.7 or later at run time. Skips without it unless
//! `MULTIVIEW_REQUIRE_LIBSRT_FLOOR=1`.

#![allow(clippy::print_stderr)] // A skip says why on stderr, as the srt-sys suite does.

use multiview_config::cast::CastSrtConfig;
use multiview_control::cast_srt::{derive_passphrase, stream_id_of, KEY_LEN};
use multiview_srt_sys::{SrtLib, SrtSocket, MIN_LISTENER_LIBSRT};

use super::*;
use crate::cast_srt::{CliCastSrt, QUEUE_AGE, QUEUE_BYTES, QUEUE_PACKETS};

/// The ladder body of the Android TV app.
const APP_PROBE: &str = r#"{"v":1,"receiver":{"kind":"android-tv","build":"t"},"caps":{"srt":"1.5.7","frames":null},"clock":{"t0":1}}"#;

fn libsrt_ready() -> bool {
    let required =
        std::env::var_os("MULTIVIEW_REQUIRE_LIBSRT_FLOOR").is_some_and(|value| value == "1");
    match SrtLib::shared() {
        Ok(lib) if lib.version() >= MIN_LISTENER_LIBSRT => true,
        other => {
            assert!(!required, "libsrt >= 1.5.7 must load here: {other:?}");
            eprintln!("SKIP: no libsrt >= 1.5.7");
            false
        }
    }
}

/// One stream of the running output with the SRT rung bound.
struct Rung {
    addr: std::net::SocketAddr,
    srt: Arc<CliCastSrt>,
    port: u16,
    token: String,
    _runtime: tokio::runtime::Runtime,
}

fn rung(ctl: &Ctl) -> Rung {
    let port = std::net::UdpSocket::bind("[::1]:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut config = CastSrtConfig::default();
    config.enabled = true;
    config.port = port;
    config.latency_ms = 120;
    config.host = Some("::1".to_owned());
    let srt = CliCastSrt::new(config, Some(Arc::clone(&ctl.windows)));
    srt.start().unwrap();
    wait_for("the cast SRT listener", Duration::from_secs(10), || {
        srt.running().then_some(())
    });
    let shared: multiview_control::cast_srt::SharedCastSrt = srt.clone();
    let (addr, runtime) = serve_control_with(&ctl.cast, Arc::clone(&ctl.routing), move |state| {
        state
            .with_cast_ladder(vec!["srt".into(), "hls".into()])
            .with_cast_android_tv(true)
            .with_cast_srt(shared)
    });
    let path = create_stream(addr, "op.op-secret");
    let token = path.split('/').nth(2).unwrap().to_owned();
    Rung {
        addr,
        srt,
        port,
        token,
        _runtime: runtime,
    }
}

impl Rung {
    /// A one-time selector from a ladder call.
    fn selector(&self) -> String {
        wait_for("an srt offer", Duration::from_secs(20), || {
            let (status, body) = http_call(
                self.addr,
                "POST",
                &format!("/cast/{}/ladder", self.token),
                None,
                APP_PROBE,
            );
            let doc: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let sid = (status == 200 && doc["attach"]["rung"] == "srt")
                .then(|| doc["attach"]["sid"].as_str().unwrap().to_owned());
            if sid.is_none() {
                std::thread::sleep(Duration::from_millis(500));
            }
            sid
        })
    }

    /// Connect with a fresh selector; `stall`: a small receive buffer and no
    /// too-late drop.
    fn connect(&self, stall: bool) -> SrtSocket {
        let sid = self.selector();
        let pass = derive_passphrase(&self.token, &sid).unwrap();
        let addr = std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, self.port));
        let (id, timeout) = (stream_id_of(&sid), Duration::from_secs(3));
        if stall {
            SrtSocket::connect_stallable(addr, &id, &pass, KEY_LEN, 120, timeout, 64 * 1024)
        } else {
            SrtSocket::connect(addr, &id, &pass, KEY_LEN, 120, timeout)
        }
        .expect("the receiver connects")
    }

    fn sessions(&self) -> usize {
        self.srt.session_totals().3
    }
}

/// Bytes read from `socket` within `bound`.
fn read_for(socket: &SrtSocket, bound: Duration) -> usize {
    let start = Instant::now();
    let mut total = 0;
    let mut buf = [0_u8; 1500];
    while start.elapsed() < bound {
        match socket.recv(&mut buf) {
            Ok(Some(n)) => total += n,
            Ok(None) => {}
            Err(_) => break,
        }
    }
    total
}

/// Ticks of the stalled-reader run: 84 s of output (attach, 6 s of play, a
/// 60 s stall, then the resume).
const STALL_TICKS: u64 = 84 * FPS;

/// Resident set size of this process, bytes (`/proc/self/status`).
fn rss_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
        .map_or(0, |kib| kib * 1024)
}

/// What the stalled-reader run measured.
#[derive(Default)]
struct Soak {
    worst: (usize, usize, Duration),
    samples_with_a_session: u64,
    rss: (u64, u64),
    read_before: usize,
    read_after: usize,
    sessions_before_resume: usize,
    /// `(write-deadline closes, other send failures, longest timed-out send ms)`
    /// before the reader resumed.
    closes: (u64, u64, u64),
}

/// A real libsrt caller (64 KiB receive buffer, no too-late drop) stops
/// reading for 60 s, then resumes. The send buffer fills and the writer's 5 s
/// deadline ends the session (proved by the writer's close cause, not by the
/// session being gone); the receiver re-attaches with a new ladder call and
/// plays. Throughout, every attachment queue stays within 512 packets, 8 MiB
/// and 2 s; the clock loses zero ticks and the HLS binding zero packets against
/// a control run of the same length ([`relative_violations_for`], whose
/// negative control is the shared-stall test of the `MoQ` rung).
///
/// RSS is a MEASUREMENT here, printed and not accepted or refused: this process
/// grows by about 355 KiB/s with or without an SRT viewer, so it cannot show
/// decision 6's return to within 16 MiB of the start. The absolute bound is
/// asserted on the SRT path alone, in its own process, by
/// `cast_srt::tests::a_stalled_readers_memory_returns_within_16_mib`.
/// Two runs of 84 s: run it alone (`--test-threads=1`).
#[test]
#[allow(clippy::too_many_lines)] // One linear soak: control run, stall, sampling, assertions.
fn u_a_reader_stalled_for_60_s_costs_the_clock_nothing_and_memory_returns() {
    const MIB: u64 = 1024 * 1024;
    if !libsrt_ready() {
        return;
    }
    let control_rss = Arc::new(AtomicU64::new(0));
    let control = {
        let seen = Arc::new(Mutex::new(ChaosSeen::default()));
        let (record, grown) = (Arc::clone(&seen), Arc::clone(&control_rss));
        let run = bounded(Duration::from_secs(200), move || {
            drive_in(
                "cast_u0",
                Until::Ticks(STALL_TICKS),
                Setup::LIVE,
                |_| {},
                move |ctl| {
                    ctl.wait_tick(CHAOS_AT);
                    // RSS at the same points as the stalled run.
                    ctl.run_seconds(6);
                    let before = rss_bytes();
                    record.lock().unwrap().progress = ctl.sample_progress(STALL_TICKS - 10);
                    std::thread::sleep(Duration::from_secs(1));
                    grown.store(rss_bytes().saturating_sub(before), Ordering::Release);
                },
            )
        });
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        (run, seen)
    };
    let seen = Arc::new(Mutex::new((ChaosSeen::default(), Soak::default())));
    let record = Arc::clone(&seen);
    let run = bounded(Duration::from_secs(200), move || {
        drive_in(
            "cast_u1",
            Until::Ticks(STALL_TICKS),
            Setup::LIVE,
            |_| {},
            move |ctl| {
                ctl.wait_tick(CHAOS_AT);
                let rung = rung(ctl);
                let socket = rung.connect(true);
                let sampling = Arc::new(AtomicBool::new(true));
                let sampler = {
                    let (srt, on) = (Arc::clone(&rung.srt), Arc::clone(&sampling));
                    std::thread::spawn(move || {
                        let mut worst = (0_usize, 0_usize, Duration::ZERO);
                        let mut samples = 0_u64;
                        while on.load(Ordering::Acquire) {
                            for (p, b, age) in srt.queue_depths() {
                                worst = (worst.0.max(p), worst.1.max(b), worst.2.max(age));
                                samples += 1;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        (worst, samples)
                    })
                };
                // Play 6 s, then stop reading for 60 s (the socket stays open).
                let read_before = read_for(&socket, Duration::from_secs(6));
                let rss_before = rss_bytes();
                let stall_until = ctl.tick() + 60 * FPS;
                // The receiver keeps calling while its picture stalls, so its
                // token stays live (decision 5.5) and it can re-attach.
                let keepalive_stop = Arc::new(AtomicBool::new(false));
                let keepalive = {
                    let (stop, addr, token) =
                        (Arc::clone(&keepalive_stop), rung.addr, rung.token.clone());
                    std::thread::spawn(move || {
                        while !stop.load(Ordering::Acquire) {
                            let _ = http_call(
                                addr,
                                "POST",
                                &format!("/cast/{token}/ladder"),
                                None,
                                "{\"v\":1,\"clock\":{\"t0\":1}}",
                            );
                            for _ in 0..50 {
                                if stop.load(Ordering::Acquire) {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(100));
                            }
                        }
                    })
                };
                let mut progress = ctl.sample_progress(stall_until);
                let sessions_before_resume = rung.sessions();
                let stats = rung.srt.stats();
                let closes = (
                    stats.write_deadline_closes.load(Ordering::Acquire),
                    stats.write_broken_closes.load(Ordering::Acquire),
                    stats.write_deadline_ms.load(Ordering::Acquire),
                );
                drop(socket);
                let again = rung.connect(false);
                let reader = std::thread::spawn(move || {
                    let n = read_for(&again, Duration::from_secs(10));
                    (n, again)
                });
                progress.extend(ctl.sample_progress(STALL_TICKS - 10));
                let (read_after, again) = reader.join().unwrap();
                drop(again);
                keepalive_stop.store(true, Ordering::Release);
                keepalive.join().unwrap();
                std::thread::sleep(Duration::from_secs(1));
                let rss_after = rss_bytes();
                sampling.store(false, Ordering::Release);
                let (worst, samples_with_a_session) = sampler.join().unwrap();
                rung.srt.shutdown();
                let mut seen = record.lock().unwrap();
                seen.0.progress = progress;
                seen.1 = Soak {
                    worst,
                    samples_with_a_session,
                    rss: (rss_before, rss_after),
                    read_before,
                    read_after,
                    sessions_before_resume,
                    closes,
                };
            },
        )
    });
    let (seen, soak) = std::mem::take(&mut *seen.lock().unwrap());
    let grown = control_rss.load(Ordering::Acquire);
    let detail = format!(
        "queue max {:?} over {} samples, rss before/after {:?} MiB (control grew {} MiB), \
         read {} then {} bytes, sessions before resume {}, closes (deadline, other, ms) {:?}",
        soak.worst,
        soak.samples_with_a_session,
        (soak.rss.0 / MIB, soak.rss.1 / MIB),
        grown / MIB,
        soak.read_before,
        soak.read_after,
        soak.sessions_before_resume,
        soak.closes,
    );
    eprintln!("cast srt soak: {detail}");
    assert!(
        soak.read_before > 50_000,
        "played before the stall: {detail}"
    );
    assert!(soak.read_after > 50_000, "plays after the resume: {detail}");
    assert!(soak.samples_with_a_session > 0, "{detail}");
    assert!(soak.worst.0 <= QUEUE_PACKETS, "{detail}");
    assert!(soak.worst.1 <= QUEUE_BYTES, "{detail}");
    assert!(soak.worst.2 <= QUEUE_AGE, "{detail}");
    assert!(
        soak.worst.2 > QUEUE_AGE / 2,
        "the stall backed the queue up toward its age ceiling: {detail}"
    );
    assert_eq!(soak.sessions_before_resume, 0, "{detail}");
    let (deadline_closes, other_closes, timed_out_ms) = soak.closes;
    assert_eq!(
        (deadline_closes, other_closes),
        (1, 0),
        "the stalled session ended on its write deadline and nothing else: {detail}"
    );
    assert!(
        (4_900..=7_000).contains(&timed_out_ms),
        "the send that timed out ran for the 5 s deadline: {detail}"
    );
    assert!(
        control.0.hls_audio_packets > 0,
        "the run carries program audio"
    );
    assert_eq!(
        relative_violations_for(&control, &run, &seen, STALL_TICKS),
        Vec::<String>::new(),
        "{detail}"
    );
}
