//! Handlers cannot pin a request permit or a task forever (#358 review
//! invariants F3), handshakes are capped separately (F2), and the session
//! close runs on the connection's runtime (F1).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Buf, Bytes};
use common::*;
use http_body_util::BodyExt as _;
use multiview_h3::capsule::{Capsule, CapsuleParser};
use multiview_h3::{
    AdmitToken, BoxFuture, Counters, H3Limits, RequestBody, ResponseBody, Site, WtHandler,
    WtSession,
};
use tokio::sync::mpsc;
use web_transport_trait::Session as _;

/// `/never` never answers; `/big` answers 8 MiB.
struct SlowSite;

impl Site for SlowSite {
    fn call(
        &self,
        req: http::Request<RequestBody>,
        _peer: SocketAddr,
    ) -> BoxFuture<'static, http::Response<ResponseBody>> {
        let path = req.uri().path().to_owned();
        Box::pin(async move {
            // These GETs have no body. Observe the client's FIN before
            // stalling or answering: dropping an unread request here can
            // race finish() with a clean STOP_SENDING (H3_NO_ERROR).
            assert!(req.into_body().frame().await.is_none());
            match path.as_str() {
                "/never" => std::future::pending().await,
                "/big" => http::Response::new(full_body(vec![7u8; 8 << 20])),
                _ => http::Response::new(full_body(Bytes::from_static(b"ok"))),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn site_that_never_answers_is_reset_and_frees_its_permit() {
    let limits = H3Limits {
        max_concurrent_requests: 1,
        response_head_timeout: Duration::from_millis(500),
        ..H3Limits::default()
    };
    let server = start(Arc::new(SlowSite), None, limits, None).await;
    let mut client = h3_client(&server).await;
    let started = Instant::now();
    let stuck = async {
        let mut stream = client
            .send
            .send_request(request(http::Method::GET, "/never"))
            .await
            .unwrap();
        stream.finish().await.unwrap();
        stream.recv_response().await
    };
    let err = tokio::time::timeout(TIMEOUT, stuck)
        .await
        .expect("the stuck request was never reset")
        .expect_err("the stuck request was answered");
    assert!(format!("{err:?}").contains("REQUEST_REJECTED"), "{err:?}");
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(
        Counters::get(&server.endpoint.counters().response_timeouts),
        1
    );
    // The only permit is free again: the next request is served (retry
    // briefly: the permit is released when the server task finishes).
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let fut = async {
            let mut stream = client
                .send
                .send_request(request(http::Method::GET, "/ok"))
                .await
                .ok()?;
            stream.finish().await.ok()?;
            stream.recv_response().await.ok()
        };
        if let Some(resp) = fut.await {
            assert_eq!(resp.status(), 200);
            break;
        }
        assert!(Instant::now() < deadline, "the permit was never released");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_write_without_progress_is_reset() {
    let limits = H3Limits {
        response_stall_timeout: Duration::from_millis(500),
        ..H3Limits::default()
    };
    let server = start(Arc::new(SlowSite), None, limits, None).await;
    let mut client = h3_client(&server).await;
    let mut stream = client
        .send
        .send_request(request(http::Method::GET, "/big"))
        .await
        .unwrap();
    stream.finish().await.unwrap();
    let resp = tokio::time::timeout(TIMEOUT, stream.recv_response())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resp.status(), 200);
    // Do not read: the server runs out of flow-control credit, then resets.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let drained = tokio::time::timeout(TIMEOUT, async {
        let mut total = 0usize;
        loop {
            match stream.recv_data().await {
                Ok(Some(mut chunk)) => {
                    total += chunk.remaining();
                    chunk.advance(chunk.remaining());
                }
                Ok(None) => return Ok(total),
                Err(err) => return Err((total, err)),
            }
        }
    })
    .await
    .expect("the stalled response neither ended nor was reset");
    let (total, err) = drained.expect_err("the full 8 MiB arrived: no stall happened");
    assert!(total < 8 << 20, "{total}");
    assert!(format!("{err:?}").contains("REQUEST_CANCELLED"), "{err:?}");
}

/// Hands every session out; the handler future itself ignores `closed()`
/// and only ends when dropped (observed via `dropped`).
struct StubbornHandler {
    sessions: mpsc::UnboundedSender<WtSession>,
    dropped: Arc<AtomicBool>,
    hold_session: bool,
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl WtHandler for StubbornHandler {
    fn admit(
        &self,
        _req: &http::request::Parts,
        _peer: SocketAddr,
    ) -> Result<AdmitToken, http::StatusCode> {
        Ok(Box::new(()))
    }

    fn accept(
        &self,
        session: WtSession,
        _token: AdmitToken,
        _req: http::request::Parts,
        _peer: SocketAddr,
    ) -> BoxFuture<'static, ()> {
        let flag = DropFlag(Arc::clone(&self.dropped));
        let _ = self.sessions.send(session.clone());
        let hold = self.hold_session;
        Box::pin(async move {
            let _flag = flag;
            if hold {
                let _session = session;
                std::future::pending::<()>().await;
            }
        })
    }

    fn protocols(&self) -> &[&'static str] {
        &[]
    }
}

async fn wt_server(
    limits: H3Limits,
    hold_session: bool,
) -> (Server, mpsc::UnboundedReceiver<WtSession>, Arc<AtomicBool>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let dropped = Arc::new(AtomicBool::new(false));
    let handler = Arc::new(StubbornHandler {
        sessions: tx,
        dropped: Arc::clone(&dropped),
        hold_session,
    });
    let server = start(TestSite::new(), Some(handler), limits, None).await;
    (server, rx, dropped)
}

async fn connect(client: &mut Client) -> ClientStream {
    let fut = async {
        let mut stream = client
            .send
            .send_request(connect_request("/moq/x", None))
            .await
            .unwrap();
        let resp = stream.recv_response().await.unwrap();
        assert_eq!(resp.status(), 200);
        stream
    };
    tokio::time::timeout(TIMEOUT, fut).await.expect("CONNECT")
}

/// Reads the CONNECT stream until a CLOSE capsule (or its end).
async fn recv_close(stream: &mut ClientStream) -> Option<(u32, String)> {
    let mut parser = CapsuleParser::new();
    let mut out = Vec::new();
    let fut = async {
        while let Ok(Some(mut chunk)) = stream.recv_data().await {
            let bytes = chunk.copy_to_bytes(chunk.remaining());
            parser.feed(&bytes, &mut out).ok()?;
            for c in out.drain(..) {
                if let Capsule::Close { code, reason } = c {
                    return Some((code, reason));
                }
            }
        }
        None
    };
    tokio::time::timeout(TIMEOUT, fut)
        .await
        .expect("no capsule")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handler_ignoring_close_is_dropped_after_the_grace() {
    let limits = H3Limits {
        wt_close_grace: Duration::from_millis(400),
        ..H3Limits::default()
    };
    let (server, mut sessions, dropped) = wt_server(limits, true).await;
    let mut client = h3_client(&server).await;
    let mut stream = connect(&mut client).await;
    let session = tokio::time::timeout(TIMEOUT, sessions.recv())
        .await
        .unwrap()
        .unwrap();
    // The client closes the session.
    stream
        .send_data(Bytes::from(multiview_h3::capsule::encode_close(3, "bye")))
        .await
        .unwrap();
    // Once the server reads CLOSE it may stop receiving before our FIN
    // arrives (#414). Only accept that clean stop, and prove the server
    // actually received the capsule rather than treating EOF as CLOSE.
    if let Err(err) = stream.finish().await {
        assert!(
            matches!(&err, h3::error::StreamError::RemoteTerminate { code }
                if *code == h3::error::Code::H3_NO_ERROR),
            "unexpected CONNECT finish error: {err:?}"
        );
    }
    let closed_at = Instant::now();
    let deadline = closed_at + Duration::from_millis(150) + TIMEOUT;
    let close = tokio::time::timeout(TIMEOUT, session.closed())
        .await
        .expect("server did not observe CLOSE");
    assert!(
        matches!(&close, multiview_h3::WtError::SessionClosed { code: 3, reason } if reason == "bye"),
        "unexpected session close: {close:?}"
    );
    drop(session);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !dropped.load(Ordering::SeqCst),
        "dropped before the grace ran out"
    );
    while !dropped.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the handler was never dropped");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(closed_at.elapsed() >= Duration::from_millis(350));
    // The connection keeps serving pages.
    let (resp, _) = fetch(&mut client.send, request(http::Method::GET, "/")).await;
    assert_eq!(resp.status(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_from_another_runtime_still_sends_the_capsule() {
    let (server, mut sessions, _dropped) = wt_server(H3Limits::default(), false).await;
    let mut client = h3_client(&server).await;
    let mut stream = connect(&mut client).await;
    let session = tokio::time::timeout(TIMEOUT, sessions.recv())
        .await
        .unwrap()
        .unwrap();
    // A task on a different (current-thread) runtime closes the session and
    // that runtime is gone right after: nothing may depend on it.
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            session.close(42, "elsewhere");
        });
        drop(rt);
    })
    .join()
    .unwrap();
    assert_eq!(
        recv_close(&mut stream).await,
        Some((42, "elsewhere".to_owned()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_handle_dropped_without_a_runtime_still_closes() {
    let (server, mut sessions, _dropped) = wt_server(H3Limits::default(), false).await;
    let mut client = h3_client(&server).await;
    let mut stream = connect(&mut client).await;
    let session = tokio::time::timeout(TIMEOUT, sessions.recv())
        .await
        .unwrap()
        .unwrap();
    // The handler returned and dropped its clone; this is the last one.
    std::thread::spawn(move || drop(session)).join().unwrap();
    assert_eq!(recv_close(&mut stream).await, Some((0, String::new())));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_cap_refuses_without_touching_connections() {
    let limits = H3Limits {
        max_handshakes: 0,
        ..H3Limits::default()
    };
    let server = start(TestSite::new(), None, limits, None).await;
    assert!(quic_connect(&server, b"h3").await.is_err());
    assert_eq!(
        Counters::get(&server.endpoint.counters().handshakes_refused),
        1
    );
    assert_eq!(
        Counters::get(&server.endpoint.counters().connections_refused),
        0
    );
}

/// A session closed with a code while it still has open streams: the peer
/// must be able to read the code before any of those streams is reset.
/// QUIC does not order frames across streams, so a reset sent first ends
/// the peer's session on its own and it never reads the code (a refused
/// publisher saw a bare close and redialled for ever).
///
/// The peer holds the capsule unread: as long as it has not acted on the
/// close (the connection stays open), no reset or stop may reach it, for
/// the whole linger. Only then does it read the code.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_code_is_readable_before_its_streams_are_reset() {
    let (server, mut sessions, _dropped) = wt_server(H3Limits::default(), false).await;
    let mut client = h3_client(&server).await;
    let mut stream = connect(&mut client).await;
    let session = tokio::time::timeout(TIMEOUT, sessions.recv())
        .await
        .unwrap()
        .unwrap();
    let mut uni = session.open_uni().await.unwrap();
    web_transport_trait::SendStream::write(&mut uni, b"payload")
        .await
        .unwrap();
    let (_, mut recv, _) = tokio::time::timeout(TIMEOUT, client.uni.recv())
        .await
        .unwrap()
        .unwrap();
    // A peer stream the server is reading: its stop must wait too.
    let mut peer_uni = client.conn.open_uni().await.unwrap();
    peer_uni.write_all(&wt_uni(b'x')).await.unwrap();
    // Close with a code, then drop the unfinished stream (as moq does).
    session.close(422, "refused");
    drop(uni);
    drop(session);
    // Watch, in order, for the first thing that ends either stream: our
    // reset of the server's stream, and the server's stop of ours.
    let reset = tokio::spawn(async move {
        let mut buf = [0u8; 64];
        loop {
            match recv.read(&mut buf).await {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return Instant::now(),
            }
        }
    });
    let stopped = tokio::spawn(async move {
        let _ = peer_uni.stopped().await;
        Instant::now()
    });
    // The capsule must be in hand before either ends. This peer never
    // closes the connection, so both end only after the linger; no bound
    // other than TIMEOUT, so a stalled host cannot fail this.
    assert_eq!(
        recv_close(&mut stream).await,
        Some((422, "refused".to_owned()))
    );
    let capsule = Instant::now();
    for (what, task) in [("reset", reset), ("stop", stopped)] {
        if !task.is_finished() {
            continue;
        }
        let ended = task.await.unwrap();
        assert!(
            ended >= capsule,
            "the {what} reached the peer {:?} before the close code",
            capsule - ended
        );
    }
}

/// A WebTransport uni stream header for the first session (the CONNECT on
/// client bidi stream 0): type 0x54 as a 2-byte varint, then the session
/// id, then one payload byte.
fn wt_uni(byte: u8) -> [u8; 4] {
    [0x40, 0x54, 0x00, byte]
}

/// The handler side of a session the tests drive by hand.
async fn session_pair() -> (Server, Client, ClientStream, WtSession) {
    let (server, mut sessions, _dropped) = wt_server(H3Limits::default(), false).await;
    let mut client = h3_client(&server).await;
    let stream = connect(&mut client).await;
    let session = tokio::time::timeout(TIMEOUT, sessions.recv())
        .await
        .unwrap()
        .unwrap();
    (server, client, stream, session)
}

/// Once `close()` returns, nothing more is sent or read on the session,
/// on any handle or stream, at once (a revoke or fence acts immediately),
/// even though the capsule may not be on the wire yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_close_returns_nothing_more_is_sent_or_read() {
    use web_transport_trait::{RecvStream as _, SendStream as _};
    let (server, client, _stream, session) = session_pair().await;
    let other = session.clone();
    let mut uni = session.open_uni().await.unwrap();
    uni.write(b"before").await.unwrap();
    let (mut bi_send, mut bi_recv) = session.open_bi().await.unwrap();
    bi_send.write(b"before").await.unwrap();
    // The peer opens a stream and keeps sending on it.
    let mut peer = client.conn.open_uni().await.unwrap();
    peer.write_all(&wt_uni(b'a')).await.unwrap();
    let mut accepted = tokio::time::timeout(TIMEOUT, session.accept_uni())
        .await
        .unwrap()
        .unwrap();
    let mut first = [0u8; 1];
    assert_eq!(accepted.read(&mut first).await.unwrap(), Some(1));

    session.close(9, "revoked");
    let now = TIMEOUT;
    for (what, res) in [
        (
            "write",
            tokio::time::timeout(now, uni.write(b"after"))
                .await
                .map(|r| r.map(|_| ())),
        ),
        (
            "bi write",
            tokio::time::timeout(now, bi_send.write(b"after"))
                .await
                .map(|r| r.map(|_| ())),
        ),
        (
            "open_uni",
            tokio::time::timeout(now, other.open_uni())
                .await
                .map(|r| r.map(|_| ())),
        ),
        (
            "open_bi",
            tokio::time::timeout(now, other.open_bi())
                .await
                .map(|r| r.map(|_| ())),
        ),
        (
            "accept_uni",
            tokio::time::timeout(now, other.accept_uni())
                .await
                .map(|r| r.map(|_| ())),
        ),
        (
            "accept_bi",
            tokio::time::timeout(now, other.accept_bi())
                .await
                .map(|r| r.map(|_| ())),
        ),
        (
            "bi read",
            tokio::time::timeout(now, bi_recv.read(&mut first))
                .await
                .map(|r| r.map(|_| ())),
        ),
        (
            "read",
            tokio::time::timeout(now, accepted.read(&mut first))
                .await
                .map(|r| r.map(|_| ())),
        ),
        (
            "datagram",
            Ok(other.send_datagram(Bytes::from_static(b"d"))),
        ),
    ] {
        let err = res.unwrap_or_else(|_| panic!("{what} did not fail at once"));
        assert!(
            matches!(
                &err,
                Err(multiview_h3::WtError::SessionClosed { code: 9, .. })
            ),
            "{what} after close: {err:?}"
        );
    }
    // The peer keeps opening streams and sending: none of it is read.
    let rejected = Counters::get(&server.endpoint.counters().wt_streams_rejected);
    for _ in 0..4 {
        let mut late = client.conn.open_uni().await.unwrap();
        late.write_all(&wt_uni(b'z')).await.unwrap();
        let _ = peer.write_all(b"more").await;
    }
    let deadline = Instant::now() + TIMEOUT;
    while Counters::get(&server.endpoint.counters().wt_streams_rejected) < rejected + 4 {
        assert!(Instant::now() < deadline, "late streams were not rejected");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        tokio::time::timeout(now, other.accept_uni())
            .await
            .unwrap()
            .is_err(),
        "a late stream was handed to the handler"
    );
}

/// The first close wins: a second close neither changes the code the
/// handler sees nor the one the peer reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_closes_the_first_code_wins() {
    let (_server, _client, mut stream, session) = session_pair().await;
    session.close(7, "first");
    session.close(8, "second");
    assert!(matches!(
        session.closed().await,
        multiview_h3::WtError::SessionClosed { code: 7, ref reason } if reason == "first"
    ));
    assert_eq!(recv_close(&mut stream).await, Some((7, "first".to_owned())));
}

/// The peer's close racing a local one: the session ends with exactly one
/// of the two codes, `closed()` resolves, and nothing hangs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_close_racing_a_local_close_ends_once() {
    for _ in 0..20 {
        let (_server, _client, mut stream, session) = session_pair().await;
        let peer = async {
            let _ = stream
                .send_data(Bytes::from(multiview_h3::capsule::encode_close(5, "peer")))
                .await;
        };
        let local = async { session.close(6, "local") };
        tokio::join!(peer, local);
        let closed = tokio::time::timeout(TIMEOUT, session.closed())
            .await
            .expect("closed() never resolved");
        assert!(
            matches!(
                &closed,
                multiview_h3::WtError::SessionClosed { code: 5 | 6, .. }
            ),
            "{closed:?}"
        );
        assert!(matches!(
            session.closed().await,
            multiview_h3::WtError::SessionClosed { code, .. }
                if matches!(&closed, multiview_h3::WtError::SessionClosed { code: c, .. } if *c == code)
        ));
    }
}

/// `closed()` resolves even when the runtime serving the connection shuts
/// down right after the close (its tasks are dropped, not run): the close
/// is marked synchronously, not by a spawned task.
#[test]
fn closed_resolves_when_the_runtime_shuts_down() {
    let serving = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (server, client, stream, session) = serving.block_on(session_pair());
    serving.block_on(async { session.close(11, "shutdown") });
    serving.shutdown_background();
    let other = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let closed = other
        .block_on(async { tokio::time::timeout(Duration::from_secs(1), session.closed()).await });
    assert!(
        matches!(
            &closed,
            Ok(multiview_h3::WtError::SessionClosed { code: 11, .. })
        ),
        "{closed:?}"
    );
    // Their runtime is gone: do not run their destructors without one.
    #[allow(clippy::mem_forget, reason = "their runtime is gone")]
    std::mem::forget((server, client, stream, session));
}

/// Pushes 6 × 256 KiB on separate WebTransport streams the server never
/// reads; returns the bytes that got through (its connection window),
/// waiting up to `wait` for each chunk. A slow host can only under-count,
/// so `wait` is TIMEOUT where every chunk must pass and short only where
/// the count is an upper bound.
async fn pushed(client: &Client, wait: Duration) -> usize {
    let chunk = vec![0u8; 256 * 1024];
    let mut total = 0;
    let mut streams = Vec::new();
    for _ in 0..6 {
        let mut s = client.conn.open_uni().await.unwrap();
        // The header too: once the window is used up nothing moves.
        let sent = tokio::time::timeout(wait, async {
            s.write_all(&[0x40, 0x54, 0x00]).await?;
            s.write_all(&chunk).await
        })
        .await;
        if let Ok(Ok(())) = sent {
            total += chunk.len();
        }
        streams.push(s);
    }
    total
}

/// `set_receive_window` changes only its own connection's window: another
/// connection to the same endpoint keeps the configured one. (Raised here:
/// a raise is granted at once, while a cut only withholds credit until
/// the credit already granted is used up.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_receive_window_set_on_one_session_leaves_other_connections_alone() {
    const CONFIGURED: u32 = 512 * 1024;
    let mut limits = H3Limits::default();
    limits.quic.receive_window = CONFIGURED;
    let (server, mut sessions, _dropped) = wt_server(limits, false).await;
    let mut a = h3_client(&server).await;
    let _a_stream = connect(&mut a).await;
    let raised = tokio::time::timeout(TIMEOUT, sessions.recv())
        .await
        .unwrap()
        .unwrap();
    let mut b = h3_client(&server).await;
    let _b_stream = connect(&mut b).await;
    let _other = tokio::time::timeout(TIMEOUT, sessions.recv())
        .await
        .unwrap()
        .unwrap();
    raised.set_receive_window(std::num::NonZeroU32::new(4 * CONFIGURED).unwrap());
    // Must all pass: TIMEOUT per chunk (1.5 MiB within the 2 MiB window).
    let raised_total = pushed(&a, TIMEOUT).await;
    // An upper bound: a short wait can only under-count, never fail it.
    let other_total = pushed(&b, Duration::from_millis(500)).await;
    assert_eq!(raised_total, 6 * 256 * 1024, "the raise did not apply");
    assert!(
        other_total <= 2 * 256 * 1024,
        "the other connection was raised too: {other_total} bytes"
    );
}
