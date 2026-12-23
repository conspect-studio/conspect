//! Chaos for the TCP door (invariants #1 and #10, issue #290): attack the TCP
//! door while the REAL engine tick loop (`EngineRuntime` + `RealtimePacer`)
//! runs on a separate program runtime.
//!
//! The attacker runs in-process, so its CPU competes with the clock; the test
//! therefore compares like with like (the `chaos_flood.rs` pattern, #321,
//! #284). Three runs, the same paced attack generator in two of them:
//! * `idle`: the TCP door up, no attack;
//! * `attack_door_on`: the attack against the TCP door: an accept/connect
//!   flood from many loopback sources (most connections idle, a first-byte
//!   slowloris), TLS slowloris (`0x16` then stall), half-open TLS (a full
//!   `ClientHello` then nothing), stuck ICE-TCP readers (never read while the
//!   consumer pushes megabytes at them), oversized probation frames and
//!   garbage first bytes;
//! * `attack_door_off`: the door shut down and the same port served by a
//!   trivial baseline (a plain `TcpListener` on its own 2-worker runtime that
//!   reads and discards each connection with a 5 s deadline), the same attack.
//!
//! The attack is paced to `FRONTDOOR_TCP_CHAOS_CPS` connection attempts per
//! second in total (default 2000: far above the 512 cap's turnover, so every
//! attack kind runs and the held population stays far above the cap).
//!
//! Asserted (counts and design bounds; the raw, unattributed, cross-leg
//! repeat-count comparison the original #722 flake broke on a loaded runner
//! is retired on Linux in favour of an ATTRIBUTABLE comparison below, but a
//! real door-induced regression must still fail everywhere — review of the
//! #722 fix series found it had gone too far and removed real signal; this
//! repair restores it on an attributable/control basis instead of the raw
//! basis that flaked):
//! the door-on leg runs a heavier attacker in-process than door-off (24 attack
//! tasks competing for the runner's CPU alongside the baseline's own accept
//! loop), so on a loaded CI runner the two legs are not directly comparable by
//! raw repeat count under host noise — a runner-level stall during the
//! heavier leg can produce extra repeats by design (ADR-T018: the clock
//! absorbs a stall it cannot prevent with last-good repeats), not because the
//! door slipped the output clock. `tests/common/witness.rs` (already the fix
//! for the same class of flake in `chaos_flood.rs`/#289/#321) attributes each
//! repeat to a witnessed whole-process stall instead of comparing raw counts
//! where that attribution is reliable:
//! * cadence: each run emits `elapsed / period` ticks within 2, consecutive
//!   indices, exact PTS from the tick — on EVERY platform, unconditionally
//!   (restored in this repair: the #722 series loosened this to a wide
//!   proportional floor/ceiling on macOS, `MACOS_MIN_TICK_FRACTION`/
//!   `MACOS_MAX_TICK_MULTIPLE`, which is not read from the witness at all
//!   and so had no reason to be looser than the exact bound Linux keeps);
//! * every leg's `frames_repeated` counter equals the number of captured
//!   `TickRecord`s marked `repeat` (the first-tick compose-deadline
//!   placeholder included): the counter and the record stream the rest of
//!   this test judges are the same set, on every platform (review finding
//!   F722-2);
//! * `idle` (door up, nothing attacking it) must show ZERO repeats, on
//!   every platform (restored in this repair for macOS; Linux already
//!   requires every idle repeat to be witness-explained, which an
//!   unprovoked idle run never produces in practice — the explicit
//!   `== 0` makes that a hard requirement instead of an implied one);
//! * Linux (where the stall witness is reliable): every repeat in every leg
//!   (idle, door-on, door-off) is explained by a witnessed stall inside its
//!   `[deadline, emit]` window; unexplained repeats fail (as before). Beyond
//!   that per-tick pass/fail, the door-on leg's ATTRIBUTABLE lateness (raw
//!   lateness minus whatever a witnessed stall covers, never negative, so
//!   host noise is removed before legs are compared — review finding F722-2:
//!   a per-tick pass alone can excuse a door-induced delay that stays just
//!   under one period) and attributable repeat count are each bounded against
//!   the worse of idle/door-off by the ORIGINAL pre-#722 margins (4 ms p99,
//!   one full period for max lateness, one tick for repeats — attribution is
//!   what makes these tight margins safe against runner noise now; see
//!   `ATTRIBUTABLE_P99_MARGIN_NS`/`ATTRIBUTABLE_MAX_MARGIN_NS`/`ATTRIBUTABLE_REPEATS_MARGIN`);
//! * other platforms (the stall witness is unreliable there, e.g. macOS
//!   timer-coalesced sleeps give false gaps): judged by a deterministic,
//!   ABSOLUTE per-leg oracle — repeats, p99 and worst-tick lateness each stay
//!   under a fixed bound generous enough for ordinary CI-runner noise but
//!   tight enough to catch a real clock slip (review finding F722-1) — plus
//!   a restored macOS-valid on-vs-control check, `assert_macos_on_vs_control`
//!   (this repair): the original repeat-margin formula, a raw (not
//!   attributable) comparison that is still a real signal underneath the
//!   absolute percentage ceiling alone, which this repair found was wide
//!   enough to hide a door-induced regression failing the original two
//!   repeats versus zero case;
//! * the door's `open_connections` gauge never exceeds `max_connections`;
//! * Linux: resident memory after a further attack, in a child process, is within
//!   [`RSS_BOUND_KB`] of what it was before;
//! * Linux: the process fd count returns to its baseline (+ slack) after the
//!   attack stops (every refused / timed-out connection was really closed);
//! * every door defence fired, stuck ICE-TCP writers included.
//!
//! Duration per run: `FRONTDOOR_TCP_CHAOS_SECS` (default 4 s).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::print_stderr
)]

// The stall-witness clock harness (shared with `chaos_flood.rs`/#289/#321),
// loaded under its own module name: `mod common;` below is this file's
// TCP-door helpers (`common/mod.rs`), a different module.
mod common;
#[path = "common/witness.rs"]
mod witness;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{binding_request, frame, site_config, FixedSite};
use multiview_frontdoor::{FrontDoor, FrontDoorConfig, SiteService, TcpDoorConfig, TlsRouting};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use witness::{
    assert_cadence, assert_shape, attributable_percentile_ns, attributable_repeats, cadence,
    lateness_percentile_ns, max_attributable_lateness_ns, max_lateness_ns, report, run_clock,
    ClockRun, TickRecord, WITNESS_RELIABLE,
};

/// Growth allowed once an attack has stopped (see [`check_memory`]): it was
/// 64 MiB when it also had to cover memory glibc had kept.
#[cfg(target_os = "linux")]
const RSS_BOUND_KB: u64 = 32 * 1024;
/// Growth allowed at any moment of the attack, the attacker's own memory
/// included: 30-46 MB was seen.
#[cfg(target_os = "linux")]
const RSS_PEAK_BOUND_KB: u64 = 128 * 1024;
const MAX_CONNECTIONS: usize = 512;
const FD_SLACK: usize = 32;
/// Attack tasks: six kinds x four lanes.
const ATTACK_TASKS: u64 = 24;

/// Linux (`WITNESS_RELIABLE`) on-vs-control margin (issue #722 F722-2,
/// repair restoring the original slice-1 margins onto the attributable
/// quantity): once host noise is removed by subtracting the witnessed
/// stall from each tick's lateness (never substituted whole, see
/// `attributable_lateness_ns`), the door-on leg's ATTRIBUTABLE p99, max
/// lateness and repeat count must not exceed the worse of idle/door-off by
/// more than the original margins: 4 ms p99, one full period max lateness,
/// and one repeat. The max bound compares attributable `on` lateness against
/// raw control max plus one period, matching the original raw max bound while
/// allowing witnessed host stalls to be subtracted from the attack leg.
const ATTRIBUTABLE_P99_MARGIN_NS: i64 = 4_000_000;
const ATTRIBUTABLE_MAX_MARGIN_NS: i64 = witness::PERIOD_NS;
const ATTRIBUTABLE_REPEATS_MARGIN: i64 = 1;

/// Non-Linux (macOS; `!WITNESS_RELIABLE`) absolute per-leg oracle (issue #722
/// F722-1): the stall witness there cannot attribute anything (coalesced
/// timers produce false gaps with no stall, `witness::WITNESS_RELIABLE`'s
/// doc), so per-tick witness explanation is unavailable. Each leg is
/// instead judged on its own, absolutely, against a fixed deterministic
/// bound (never depends on another leg's runner-load noise, so the
/// original raw-count flake cannot recur): the design bound (ADR-T018) is
/// that repeats are ALLOWED under overload, so this is generous — sized
/// for a loaded 3-core CI runner (ADR-0109 #340's measured ~12-20% repeat
/// rate on macOS under control-runtime saturation plus a flood), not for
/// the production target (Linux, `mda001`).
const MACOS_MAX_REPEATS_PER_TICK_PCT: f64 = 35.0;
const MACOS_P99_BOUND_NS: i64 = 40_000_000;
const MACOS_MAX_LATENESS_BOUND_NS: i64 = 200_000_000;

/// Non-Linux (macOS) on-vs-control margin (repair, this issue): the F722-1
/// fix dropped cross-leg comparison entirely on macOS (only the absolute
/// per-leg oracle remained), leaving a door-induced regression that stays
/// under the generous absolute bound (`MACOS_MAX_REPEATS_PER_TICK_PCT`)
/// but is still clearly worse than its own control undetected. Restore a
/// macOS-valid on-vs-control check with the original exact formula
/// `on.repeats <= off.repeats + 1`, including the known 2-vs-0 failure.
/// This raw count comparison complements the generous per-leg percentage
/// oracle because the witness cannot attribute repeats on macOS.
const MACOS_REPEATS_MARGIN: u64 = 1;

fn secs() -> u64 {
    std::env::var("FRONTDOOR_TCP_CHAOS_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

fn cps() -> u64 {
    std::env::var("FRONTDOOR_TCP_CHAOS_CPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v: &u64| v > 0)
        .unwrap_or(2000)
}

fn fd_count() -> Option<usize> {
    std::fs::read_dir("/proc/self/fd").ok().map(Iterator::count)
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// A raw TLS 1.3 `ClientHello` (bytes only; never completed).
fn client_hello() -> Vec<u8> {
    let cfg = common::client_config(&[b"http/1.1"]);
    let mut conn = rustls::ClientConnection::new(
        cfg,
        rustls::pki_types::ServerName::try_from("localhost").unwrap(),
    )
    .unwrap();
    let mut out = Vec::new();
    while conn.wants_write() {
        conn.write_tls(&mut out).unwrap();
    }
    out
}

/// One connection from loopback source `127.0.0.<src>` (Linux routes 127/8),
/// falling back to 127.0.0.1.
async fn connect_from(
    src: u8,
    target: SocketAddr,
    rcvbuf: Option<u32>,
) -> Option<tokio::net::TcpStream> {
    let sock = TcpSocket::new_v4().ok()?;
    if let Some(size) = rcvbuf {
        let _ = sock.set_recv_buffer_size(size);
    }
    let local: SocketAddr = format!("127.0.0.{src}:0").parse().ok()?;
    if sock.bind(local).is_err() {
        let _ = sock.bind("127.0.0.1:0".parse().ok()?);
    }
    tokio::time::timeout(Duration::from_secs(1), sock.connect(target))
        .await
        .ok()?
        .ok()
}

struct Attack {
    stop: Arc<AtomicBool>,
    connects: Arc<AtomicU64>,
    rt: tokio::runtime::Runtime,
}

fn start_attack(target: SocketAddr, cps: u64) -> Attack {
    let stop = Arc::new(AtomicBool::new(false));
    let connects = Arc::new(AtomicU64::new(0));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("attack")
        .enable_all()
        .build()
        .unwrap();
    let hello = Arc::new(client_hello());
    // Each task paces its own attempts so the total is `cps` per second.
    let per_task = Duration::from_micros(1_000_000 * ATTACK_TASKS / cps);
    for kind in 0..6u8 {
        for lane in 0..4u8 {
            let stop = Arc::clone(&stop);
            let connects = Arc::clone(&connects);
            let hello = Arc::clone(&hello);
            rt.spawn(async move {
                let mut n = 0u32;
                let mut held = std::collections::VecDeque::new();
                let mut pace = tokio::time::interval(per_task);
                pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                while !stop.load(Ordering::Relaxed) {
                    pace.tick().await;
                    n = n.wrapping_add(1);
                    let src = 2 + u8::try_from(
                        (u32::from(kind) * 40 + u32::from(lane) * 10 + n % 10) % 250,
                    )
                    .unwrap();
                    let rcvbuf = (kind == 3).then_some(4096);
                    let Some(mut s) = connect_from(src, target, rcvbuf).await else {
                        continue;
                    };
                    connects.fetch_add(1, Ordering::Relaxed);
                    let _ = match kind {
                        // Connect flood / first-byte slowloris: send nothing.
                        0 => Ok(()),
                        // TLS slowloris: one byte of a record, then stall.
                        1 => s.write_all(&[0x16, 0x03, 0x01]).await,
                        // Half-open TLS: a full ClientHello, then nothing.
                        2 => s.write_all(&hello).await,
                        // Stuck ICE-TCP reader: Binding Request, never read.
                        3 => s.write_all(&frame(&binding_request("door:stuck"))).await,
                        // Oversized probation frame after a valid first frame.
                        4 => {
                            let mut b = frame(&binding_request("door:big"));
                            b.extend_from_slice(&4000u16.to_be_bytes());
                            b.extend_from_slice(&[0u8; 4000]);
                            s.write_all(&b).await
                        }
                        // Garbage first bytes.
                        _ => s.write_all(b"\x7fGARBAGE\x00\x00\xff\xff").await,
                    };
                    held.push_back(s);
                    // Hold up to 256 per task (the slowloris population, far
                    // above the door's cap); the door's deadlines close them.
                    if held.len() > 256 {
                        held.pop_front();
                    }
                }
            });
        }
    }
    Attack { stop, connects, rt }
}

impl Attack {
    /// Stop, tear down, and return the number of connects.
    fn stop(self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        let connects = self.connects.load(Ordering::Relaxed);
        self.rt.shutdown_timeout(Duration::from_secs(2));
        connects
    }
}

/// The door-off baseline: a dumb server on `port` with its own 2-worker
/// runtime, reading and discarding each connection with a 5 s deadline.
struct Baseline {
    rt: tokio::runtime::Runtime,
    accepted: Arc<AtomicU64>,
}

fn start_baseline(port: u16) -> Baseline {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("baseline")
        .enable_all()
        .build()
        .unwrap();
    let accepted = Arc::new(AtomicU64::new(0));
    let listener = rt.block_on(async {
        let sock = TcpSocket::new_v6().unwrap();
        sock.set_reuseaddr(true).unwrap();
        // `[::]` is dual-stack on Linux and macOS by default (bindv6only=0).
        sock.bind(SocketAddr::new("::".parse().unwrap(), port))
            .unwrap();
        sock.listen(1024).unwrap()
    });
    let count = Arc::clone(&accepted);
    rt.spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                continue;
            };
            count.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
                })
                .await;
            });
        }
    });
    Baseline { rt, accepted }
}

/// Linux (`WITNESS_RELIABLE`) on-vs-control bound, issue #722 F722-2: `on`'s
/// ATTRIBUTABLE p99, max lateness and repeat count (host noise already
/// subtracted per tick, never excused whole) must not exceed the worse of
/// `off` and `idle` by more than the corresponding margin. For max lateness,
/// compare attributable on-max with raw control max plus one period. This
/// preserves the original raw max bound while subtracting witnessed stalls
/// from the attack leg, rather than allowing nearly two periods of difference.
fn assert_attributable_bounds(name: &str, on: &ClockRun, off: &ClockRun, idle: &ClockRun) {
    let on_p99 = attributable_percentile_ns(on, 99.0);
    let off_p99 = attributable_percentile_ns(off, 99.0).max(attributable_percentile_ns(idle, 99.0));
    let on_max = max_attributable_lateness_ns(on);
    let off_max = max_lateness_ns(off).max(max_lateness_ns(idle));
    let on_repeats = attributable_repeats(on) as i64;
    let off_repeats = attributable_repeats(off).max(attributable_repeats(idle)) as i64;
    eprintln!(
        "{name}: attributable p99 {:.3} ms (control {:.3} ms), max {:.3} ms (control {:.3} ms), \
         repeats {on_repeats} (control {off_repeats})",
        on_p99 as f64 / 1e6,
        off_p99 as f64 / 1e6,
        on_max as f64 / 1e6,
        off_max as f64 / 1e6,
    );
    assert!(
        on_p99 <= off_p99 + ATTRIBUTABLE_P99_MARGIN_NS,
        "{name}: attributable p99 lateness ({:.3} ms) exceeds its control ({:.3} ms) by more \
         than {:.3} ms",
        on_p99 as f64 / 1e6,
        off_p99 as f64 / 1e6,
        ATTRIBUTABLE_P99_MARGIN_NS as f64 / 1e6
    );
    assert!(
        on_max <= off_max + ATTRIBUTABLE_MAX_MARGIN_NS,
        "{name}: attributable max lateness ({:.3} ms) exceeds its control ({:.3} ms) by more \
         than {:.3} ms",
        on_max as f64 / 1e6,
        off_max as f64 / 1e6,
        ATTRIBUTABLE_MAX_MARGIN_NS as f64 / 1e6
    );
    assert!(
        on_repeats <= off_repeats + ATTRIBUTABLE_REPEATS_MARGIN,
        "{name}: attributable repeats ({on_repeats}) exceed its control ({off_repeats}) by \
         more than {ATTRIBUTABLE_REPEATS_MARGIN}"
    );
}

/// Non-Linux (`!WITNESS_RELIABLE`, macOS) absolute per-leg oracle, issue #722
/// F722-1: the stall witness cannot attribute anything there, so judge this
/// leg deterministically on its own instead of leaving repeats, p99 and
/// worst-tick lateness completely unjudged (the gap the original #722 diff
/// left open). Fixed bounds only — never a comparison with another leg,
/// which is exactly the runner-load-dependent pattern that produced the
/// original flake.
fn assert_macos_oracle(name: &str, r: &ClockRun) {
    let repeats = r.ticks.iter().filter(|t| t.repeat).count();
    let pct = if r.ticks.is_empty() {
        0.0
    } else {
        100.0 * repeats as f64 / r.ticks.len() as f64
    };
    let p99 = lateness_percentile_ns(r, 99.0);
    let max = max_lateness_ns(r);
    eprintln!(
        "{name}: macOS oracle repeats {repeats}/{} ({pct:.1}%) p99 {:.3} ms max {:.3} ms",
        r.ticks.len(),
        p99 as f64 / 1e6,
        max as f64 / 1e6,
    );
    assert!(
        pct <= MACOS_MAX_REPEATS_PER_TICK_PCT,
        "{name}: {repeats}/{} ticks repeated ({pct:.1}%), above the macOS bound \
         ({MACOS_MAX_REPEATS_PER_TICK_PCT}%)",
        r.ticks.len()
    );
    assert!(
        p99 <= MACOS_P99_BOUND_NS,
        "{name}: p99 lateness {:.3} ms exceeds the macOS bound {:.3} ms",
        p99 as f64 / 1e6,
        MACOS_P99_BOUND_NS as f64 / 1e6
    );
    assert!(
        max <= MACOS_MAX_LATENESS_BOUND_NS,
        "{name}: worst tick lateness {:.3} ms exceeds the macOS bound {:.3} ms",
        max as f64 / 1e6,
        MACOS_MAX_LATENESS_BOUND_NS as f64 / 1e6
    );
}

/// macOS on-vs-control repeat bound (repair, this issue): the original
/// slice-1 formula (`on.repeats <= off.repeats + 1`) restored verbatim as
/// a RAW repeat-count comparison against the worse of door-off/idle — not
/// attributable (the witness cannot attribute anything on macOS), but
/// still a real on-vs-control signal underneath `assert_macos_oracle`'s
/// absolute percentage ceiling, which alone is too generous to catch a
/// door-induced regression that stays under 35% but is clearly worse than
/// its door-off control (the original failing case this restores: 2 repeats
/// on vs. 0 off, `2 <= 0 + 1` is false).
fn assert_idle_repeats_zero(idle: &ClockRun) {
    assert_eq!(
        idle.repeats, 0,
        "idle: no tick fell behind compose with nothing attacking the door: {idle:?}"
    );
}

fn assert_macos_on_vs_control(on: &ClockRun, off: &ClockRun) {
    eprintln!(
        "attack_door_on: macOS on-vs-control repeats {} (door-off {}, margin {MACOS_REPEATS_MARGIN})",
        on.repeats, off.repeats
    );
    assert!(
        on.repeats <= off.repeats + MACOS_REPEATS_MARGIN,
        "attack_door_on: repeats ({}) exceed door-off ({}) by more than {MACOS_REPEATS_MARGIN}",
        on.repeats,
        off.repeats
    );
}

/// The door under attack: short deadlines, a small connection cap, and a
/// consumer that pushes at stuck ICE-TCP readers. Returns its loopback address.
fn start_attacked_door() -> (FrontDoor, SocketAddr) {
    let mut door = FrontDoor::start(&FrontDoorConfig {
        port: 0,
        workers: 2,
        ..FrontDoorConfig::default()
    })
    .unwrap();
    let site: Arc<dyn SiteService> = Arc::new(FixedSite::default());
    let addr = door
        .start_tcp(
            TcpDoorConfig {
                listen: "[::]:0".parse().unwrap(),
                max_connections: MAX_CONNECTIONS,
                first_byte_timeout: Duration::from_millis(1000),
                tls_handshake_timeout: Duration::from_millis(1500),
                ice_probation: Duration::from_millis(1500),
                ice_write_timeout: Duration::from_millis(1000),
                ..TcpDoorConfig::default()
            },
            TlsRouting {
                site: Some(site_config()),
                acme: None,
            },
            Some(site),
        )
        .unwrap();
    let target = SocketAddr::new("127.0.0.1".parse().unwrap(), addr.port());
    // The consumer answers every Binding Request (ending probation) and then
    // pushes 16 KiB frames at the last 128 peers it saw: stuck readers
    // overflow (bounded by OUT_QUEUE_BYTES each, 32 MiB in total here).
    let mut lane = door.take_ice_tcp_lane().unwrap();
    let sender = lane.sender();
    door.handle().spawn(async move {
        let mut peers = std::collections::VecDeque::new();
        let push = vec![0x80u8; 16 * 1024];
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        loop {
            tokio::select! {
                f = lane.recv() => {
                    let Some(f) = f else { break };
                    let _ = sender.send(f.peer, b"\x01\x01ok");
                    peers.push_back(f.peer);
                    if peers.len() > 128 { peers.pop_front(); }
                }
                _ = tick.tick() => {
                    for p in &peers {
                        for _ in 0..8 { let _ = sender.send(*p, &push); }
                    }
                }
            }
        }
    });
    (door, target)
}

/// Set in the child process that measures memory (see [`check_memory`]).
#[cfg(target_os = "linux")]
const MEMORY_CHILD: &str = "FRONTDOOR_TCP_CHAOS_MEMORY_CHILD";

/// The memory still held once an attack stops, measured in a child process.
/// Linux only: it reads `/proc` and relies on a glibc setting.
///
/// During the attack tens of MB are in use by design: queued output for stuck
/// peers, and the attacker itself. Afterwards that is freed, but glibc keeps much
/// of it for reuse, and how much differs from run to run, so resident memory in
/// this process hid what was still held (#491: growth of 47-57 MB here and up to
/// 72 MB on CI, of which 8-12 MB was held). The child makes glibc return every
/// block of 8 KiB and over when it is freed.
#[cfg(target_os = "linux")]
fn check_memory() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "memory_child", "--ignored", "--nocapture"])
        .env(MEMORY_CHILD, "1")
        .env("MALLOC_MMAP_THRESHOLD_", "8192")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr);
    eprintln!("{text}");
    assert!(output.status.success(), "the memory check failed: {text}");
    assert!(text.contains("tcp chaos memory:"), "it did not run: {text}");
}

/// The child half of [`check_memory`]; does nothing when run directly.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "run by tcp_attack_does_not_slip_the_output_clock_and_stays_bounded in a child process"]
fn memory_child() {
    if std::env::var_os(MEMORY_CHILD).is_none() {
        return;
    }
    let (door, target) = start_attacked_door();
    let rss_before = rss_kb();
    let attack = start_attack(target, cps());
    let end = std::time::Instant::now() + Duration::from_secs(secs() + 1);
    let mut rss_peak = rss_before;
    while std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
        rss_peak = rss_peak.max(rss_kb());
    }
    let connects = attack.stop();
    // The door's own deadlines close what the attack left open.
    let stats = door.stats();
    for _ in 0..200 {
        if stats.tcp_open_connections.load(Ordering::Relaxed) == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let rss_after = rss_kb();
    let snap = stats.snapshot();
    door.shutdown_blocking();
    eprintln!(
        "tcp chaos memory: {connects} connects, rss {rss_before} -> peak {rss_peak} -> {rss_after} kB"
    );
    assert!(connects > 1000, "the attack really ran: {connects}");
    assert!(snap.ice_tcp_closed_stuck > 0, "stuck writers: {snap:?}");
    assert_eq!(snap.tcp_open_connections, 0, "{snap:?}");
    assert!(
        rss_after.saturating_sub(rss_before) < RSS_BOUND_KB,
        "RSS grew {rss_before} -> {rss_after} kB (peak {rss_peak})"
    );
    assert!(
        rss_peak.saturating_sub(rss_before) < RSS_PEAK_BOUND_KB,
        "RSS peaked {rss_before} -> {rss_peak} kB"
    );
}

#[test]
fn tcp_attack_does_not_slip_the_output_clock_and_stays_bounded() {
    let duration = Duration::from_secs(secs());

    let (door, target) = start_attacked_door();
    let port = target.port();
    let stats = door.stats();

    let cps = cps();

    // 1. Idle: door up, no attack.
    let idle = run_clock(duration, |_| {});
    report("idle", &idle);
    let fds_before = fd_count();
    let rss_before = rss_kb();

    // 2. Attack, door on.
    let max_open = Arc::new(AtomicU64::new(0));
    let sampling = Arc::new(AtomicBool::new(true));
    let sampler = {
        let max_open = Arc::clone(&max_open);
        let sampling = Arc::clone(&sampling);
        let stats = Arc::clone(&stats);
        std::thread::spawn(move || {
            while sampling.load(Ordering::Relaxed) {
                let open = stats.tcp_open_connections.load(Ordering::Relaxed);
                max_open.fetch_max(open, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let attack = start_attack(target, cps);
    std::thread::sleep(Duration::from_secs(1));
    let on = run_clock(duration, |_| {});
    let connects_on = attack.stop();
    let rss_after = rss_kb();
    report("attack_door_on", &on);

    // After the attack: every connection closes (deadlines, stuck close).
    let mut fds_after = fd_count();
    if let Some(before) = fds_before {
        for _ in 0..100 {
            if fds_after.is_some_and(|n| n <= before + FD_SLACK) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            fds_after = fd_count();
        }
    }
    for _ in 0..100 {
        if stats.tcp_open_connections.load(Ordering::Relaxed) == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    sampling.store(false, Ordering::Relaxed);
    sampler.join().unwrap();
    let snap = stats.snapshot();
    eprintln!(
        "tcp chaos door on: {connects_on} connects ({cps} cps paced), max open {} (cap {MAX_CONNECTIONS}), rss {rss_before} -> {rss_after} kB, fds {fds_before:?} -> {fds_after:?}, door {snap:?}",
        max_open.load(Ordering::Relaxed)
    );
    door.shutdown_blocking();

    // 3. Attack, door off: the same port served by the dumb baseline.
    let baseline = start_baseline(port);
    let attack = start_attack(target, cps);
    std::thread::sleep(Duration::from_secs(1));
    let off = run_clock(duration, |_| {});
    let connects_off = attack.stop();
    report("attack_door_off", &off);
    eprintln!(
        "tcp chaos door off: {connects_off} connects, baseline accepted {}",
        baseline.accepted.load(Ordering::Relaxed)
    );
    baseline.rt.shutdown_timeout(Duration::from_secs(2));

    // Every leg, every platform: consecutive indices and exact PTS, and the
    // `frames_repeated` counter matches the captured repeat records exactly
    // (issue #722 F722-2, `assert_shape` inside `assert_cadence`). Linux
    // (where the stall witness is reliable, `WITNESS_RELIABLE`) also
    // requires every repeat to be explained by a witnessed whole-process
    // stall, absolutely, per leg (unchanged from before #722).
    if !WITNESS_RELIABLE {
        eprintln!(
            "tcp chaos: repeats NOT judged per-tick on this platform (stall witness \
             unreliable); asserting one frame per tick, consecutive indices, exact PTS \
             and an absolute per-leg oracle instead (see assert_macos_oracle)"
        );
    }
    assert_cadence("idle", &idle);
    assert_cadence("attack_door_on", &on);
    assert_cadence("attack_door_off", &off);
    if WITNESS_RELIABLE {
        // F722-2: compare the door-on leg against its own control (door-off),
        // not a raw repeat count, and only after host noise (a witnessed
        // whole-process stall) is subtracted from each tick's lateness —
        // never excusing a door-induced delay just because some gap
        // overlaps its window (see `attributable_lateness_ns`). idle is the
        // lightest possible leg and folds into the "worse of" baseline so a
        // genuinely quiet door-off run cannot itself hide a door-on
        // regression.
        assert_attributable_bounds("attack_door_on", &on, &off, &idle);
    } else {
        // F722-1: macOS's witness cannot attribute anything, so each leg is
        // judged on its own against a fixed, deterministic bound instead of
        // comparing to another leg's runner-load noise (the original flake).
        assert_macos_oracle("idle", &idle);
        assert_macos_oracle("attack_door_on", &on);
        assert_macos_oracle("attack_door_off", &off);
        // F722: macOS's witness cannot attribute repeats; use the original
        // raw on-vs-control formula as well as the absolute oracle.
        assert_macos_on_vs_control(&on, &off);
    }
    assert_idle_repeats_zero(&idle);
    assert!(
        max_open.load(Ordering::Relaxed) <= MAX_CONNECTIONS as u64,
        "open connections exceeded the cap"
    );
    assert!(connects_on > 1000, "the attack really ran: {connects_on}");
    assert!(
        connects_off > 1000,
        "the baseline attack really ran: {connects_off}"
    );
    assert!(snap.tcp_first_byte_timeout > 0, "{snap:?}");
    assert!(snap.tcp_tls_handshake_timeout > 0, "{snap:?}");
    assert!(snap.tcp_classified_close > 0, "{snap:?}");
    assert!(snap.ice_tcp_rejected > 0, "{snap:?}");
    assert!(
        snap.ice_tcp_closed_stuck > 0,
        "stuck writers closed: {snap:?}"
    );
    if let (Some(before), Some(after)) = (fds_before, fds_after) {
        assert!(
            after <= before + FD_SLACK,
            "fds did not return to baseline: {before} -> {after}"
        );
    }
    assert_eq!(snap.tcp_open_connections, 0, "{snap:?}");
    // Last and alone: the clock legs above need the machine to themselves.
    #[cfg(target_os = "linux")]
    check_memory();
}

/// Deterministic, synthetic `ClockRun` fixtures and oracle tests (repair,
/// this issue): the live integration test above exercises the real engine
/// and a real attacker, so it cannot prove WHICH of the many combinations
/// the oracle must reject actually fails deterministically — a passing CI
/// run only shows that this host, this time, did not trip the bounds. These
/// tests build `ClockRun`s by hand (no engine, no network, no timing
/// dependency) and assert the macOS and Linux oracles reject exactly the
/// cases the review named, and still accept a healthy run:
/// * the original 2-vs-0 on-vs-control failure (`on <= off + 1`, 2 > 0 + 1)
///   on macOS;
/// * zero emitted ticks (a stopped/never-started clock) — on every
///   platform, independent of the wall-clock budget;
/// * a starved repeat storm (every tick a repeat) failing the macOS
///   percentage oracle;
/// * a healthy idle run (fresh ticks, no repeats, on-cadence) passing both
///   `assert_cadence` and the macOS on-vs-control check.
#[cfg(test)]
mod oracle_synthetic {
    use super::{
        assert_attributable_bounds, assert_cadence, assert_idle_repeats_zero,
        assert_macos_on_vs_control, assert_macos_oracle, cadence, witness, ClockRun, TickRecord,
    };

    /// Build a `ClockRun` of `n` consecutive ticks starting at tick 0, each
    /// `period_ns` apart. The first `repeats` ticks are repeats and receive
    /// `extra_late_ns`; all other ticks emit on time. PTS/index stay exact,
    /// while `deadline`/`emit` carry the lateness, as in the real harness.
    fn synthetic_run(n: u64, repeats: u64, extra_late_ns: i64) -> ClockRun {
        let period_ns = witness::PERIOD_NS;
        let mut ticks = Vec::with_capacity(n as usize);
        for i in 0..n {
            let deadline = i64::try_from(i).unwrap() * period_ns;
            let is_repeat = i < repeats;
            let late = if is_repeat { extra_late_ns } else { 0 };
            ticks.push(TickRecord {
                index: i,
                pts: multiview_core::time::MediaTime::from_tick(
                    i64::try_from(i).unwrap(),
                    cadence(),
                ),
                deadline,
                emit: deadline + late,
                repeat: is_repeat,
            });
        }
        ClockRun {
            ticks,
            expected: n,
            repeats,
            gaps: Vec::new(),
        }
    }

    /// Create one fresh tick with an explicit emission slip and no repeats.
    /// This isolates max lateness from both the repeat-count and cadence gates.
    fn synthetic_fresh_slip(n: u64, late_ns: i64) -> ClockRun {
        let mut run = synthetic_run(n, 0, 0);
        run.ticks[0].emit += late_ns;
        run
    }

    /// The original issue #722 failing case, restored: the door-on leg has
    /// 2 repeats, its control (door-off) has 0. The retired raw formula
    /// `on.repeats <= off.repeats + 1` fails here (`2 <= 0 + 1` is false),
    /// and so must `assert_macos_on_vs_control` (the formula this repair
    /// restores on macOS, underneath the absolute percentage oracle which
    /// alone is far too generous to catch a regression this small).
    #[test]
    #[should_panic(expected = "exceed door-off")]
    fn on_vs_control_2_vs_0_fails() {
        let on = synthetic_run(100, 2, witness::PERIOD_NS + 1_000_000);
        let off = synthetic_run(100, 0, 0);
        assert_macos_on_vs_control(&on, &off);
    }

    /// A healthy on-vs-control pair (0 repeats on both sides) must pass —
    /// the restored check must not reject ordinary quiet runs.
    #[test]
    fn on_vs_control_0_vs_0_passes() {
        let on = synthetic_run(100, 0, 0);
        let off = synthetic_run(100, 0, 0);
        assert_macos_on_vs_control(&on, &off);
    }

    /// Zero emitted ticks indicate a stopped or never-started clock, even on
    /// a platform where host pauses make the wall-clock count unreliable.
    #[test]
    #[should_panic(expected = "clock made no progress")]
    fn zero_ticks_over_a_real_window_fails() {
        let run = ClockRun {
            ticks: Vec::new(),
            expected: 120,
            repeats: 0,
            gaps: Vec::new(),
        };
        super::assert_shape("zero-ticks", &run);
    }

    /// A starved repeat storm: every tick in the run is a repeat, each
    /// badly late. `assert_macos_oracle`'s repeat-rate percentage ceiling
    /// (`MACOS_MAX_REPEATS_PER_TICK_PCT`, 35%) must reject 100%.
    #[test]
    #[should_panic(expected = "ticks repeated")]
    fn starved_repeat_storm_fails_macos_percentage_oracle() {
        let run = synthetic_run(100, 100, 50_000_000);
        assert_macos_oracle("storm", &run);
    }

    /// A starved repeat storm also fails the on-vs-control check against a
    /// quiet control, independent of the percentage oracle.
    #[test]
    #[should_panic(expected = "exceed door-off")]
    fn starved_repeat_storm_fails_on_vs_control() {
        let on = synthetic_run(100, 100, 50_000_000);
        let off = synthetic_run(100, 0, 0);
        assert_macos_on_vs_control(&on, &off);
    }

    /// A healthy idle run (on-cadence, no repeats, lateness well inside
    /// every bound) passes the live macOS gates, including the unconditional
    /// idle-repeat assertion. The Linux helper bound also accepts a healthy
    /// on/off/idle composition.
    #[test]
    fn healthy_idle_run_passes_every_oracle() {
        let idle = synthetic_run(120, 0, 0);
        assert_cadence("healthy idle", &idle);
        assert_macos_oracle("healthy idle", &idle);
        let off = synthetic_run(120, 0, 0);
        assert_idle_repeats_zero(&idle);
        assert_macos_on_vs_control(&idle, &off);
        let on = synthetic_run(120, 0, 0);
        assert_attributable_bounds("healthy linux", &on, &off, &idle);
    }

    /// `idle.repeats == 0` is asserted directly in the live test's macOS
    /// branch (the repair restoring the original slice-1 oracle): prove the
    /// predicate itself distinguishes a healthy idle run (0 repeats) from
    /// one with even a single repeat, independent of the live integration
    /// test's timing.
    #[test]
    #[should_panic(expected = "attributable max lateness")]
    fn attributable_max_over_one_period_fails_linux_bound() {
        let idle = synthetic_run(100, 0, 0);
        let off = synthetic_run(100, 0, 0);
        let on = synthetic_fresh_slip(100, witness::PERIOD_NS + 1);
        assert_attributable_bounds("on", &on, &off, &idle);
    }

    #[test]
    fn attributable_max_at_one_period_passes_linux_bound() {
        let idle = synthetic_run(100, 0, 0);
        let off = synthetic_run(100, 0, 0);
        let on = synthetic_fresh_slip(100, witness::PERIOD_NS);
        assert_attributable_bounds("on", &on, &off, &idle);
    }

    #[test]
    fn idle_repeats_must_be_exactly_zero() {
        let healthy = synthetic_run(50, 0, 0);
        assert_idle_repeats_zero(&healthy);
        let one_repeat = synthetic_run(50, 1, witness::PERIOD_NS + 1_000_000);
        assert!(std::panic::catch_unwind(|| assert_idle_repeats_zero(&one_repeat)).is_err());
    }
}
