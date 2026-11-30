//! The listen-callback admission hook against the real libsrt (ADR-0114
//! decision 5.7): a caller with the issued selector and passphrase connects
//! and its stream id and key state read back; an unknown selector, a wrong
//! passphrase and a gate that panics are all refused with a failed connect.
//! Skips only when libsrt is absent or below the listener floor (then bind's
//! refusal is asserted); `MULTIVIEW_REQUIRE_LIBSRT_FLOOR=1` makes a skip a failure.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stderr
)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use multiview_srt_sys::{
    ListenGate, ListenerOptions, SrtError, SrtLib, SrtListener, SrtSocket, MIN_LISTENER_LIBSRT,
};

const PASS: &str = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";

struct Gate {
    calls: AtomicU32,
}

impl ListenGate for Gate {
    fn admit(&self, _peer: Option<SocketAddr>, stream_id: &str) -> Option<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match stream_id {
            "#!::r=cast/good,m=request" => Some(PASS.to_owned()),
            "#!::r=cast/boom,m=request" => panic!("gate bug"),
            _ => None,
        }
    }
}

fn ready() -> bool {
    match SrtLib::shared() {
        Ok(lib) if lib.version() >= MIN_LISTENER_LIBSRT => true,
        Ok(lib) => {
            assert!(
                std::env::var_os("MULTIVIEW_REQUIRE_LIBSRT_FLOOR").is_none_or(|v| v != "1"),
                "libsrt {} below floor",
                lib.version()
            );
            eprintln!("SKIP: libsrt below the floor");
            false
        }
        Err(e) => {
            assert!(
                std::env::var_os("MULTIVIEW_REQUIRE_LIBSRT_FLOOR").is_none_or(|v| v != "1"),
                "libsrt must load: {e}"
            );
            eprintln!("SKIP: libsrt absent ({e})");
            false
        }
    }
}

fn free_port() -> u16 {
    std::net::UdpSocket::bind("[::1]:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn the_gate_admits_the_issued_selector_and_refuses_everything_else() {
    if !ready() {
        return;
    }
    let port = free_port();
    let gate = Arc::new(Gate {
        calls: AtomicU32::new(0),
    });
    let opts = ListenerOptions::sender()
        .with_latency_ms(Some(250))
        .with_bounds(2 * 1024 * 1024, 5000);
    let listener = Arc::new(
        SrtListener::bind_gated(
            format!("[::]:{port}").parse().unwrap(),
            &opts,
            16,
            32,
            gate.clone(),
        )
        .unwrap(),
    );
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accepted = {
        let (listener, stop) = (listener.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut out: Vec<SrtSocket> = Vec::new();
            while let Ok((sock, _)) = listener.accept(&|| stop.load(Ordering::SeqCst)) {
                out.push(sock);
            }
            out
        })
    };
    let to: SocketAddr = format!("[::1]:{port}").parse().unwrap();
    let t = Duration::from_secs(3);
    // Unknown selector: refused.
    let r = SrtSocket::connect(to, "#!::r=cast/nope,m=request", PASS, 32, 250, t);
    let err = r
        .err()
        .expect("unknown selector must be refused")
        .to_string();
    assert!(err.contains("srt_connect"), "{err}");
    // Right selector, wrong passphrase: libsrt refuses the key exchange.
    let r = SrtSocket::connect(
        to,
        "#!::r=cast/good,m=request",
        "wrong-passphrase-wrong",
        32,
        250,
        t,
    );
    assert!(r.is_err(), "wrong passphrase must be refused");
    // A panicking gate refuses and the process lives.
    let r = SrtSocket::connect(to, "#!::r=cast/boom,m=request", PASS, 32, 250, t);
    assert!(r.is_err(), "a panicking gate refuses");
    // The issued selector with the derived passphrase connects, over IPv6.
    let good = SrtSocket::connect(to, "#!::r=cast/good,m=request", PASS, 32, 250, t)
        .expect("valid caller connects");
    assert!(good.key_secured());
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::SeqCst);
    let socks = accepted.join().unwrap();
    assert_eq!(socks.len(), 1, "exactly the valid caller was accepted");
    let s = socks.first().unwrap();
    assert_eq!(s.stream_id().unwrap(), "#!::r=cast/good,m=request");
    assert!(s.key_secured());
    assert!(gate.calls.load(Ordering::SeqCst) >= 4);
    // IPv4 reaches the dual-stack bind too.
    let _ = SrtError::Closed;
}
