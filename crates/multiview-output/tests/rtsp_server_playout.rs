//! Live in-process RTSP server playout (OUT-2) — **ignored by default**.
//!
//! This test needs the GStreamer/GLib C stack **and** the `gst-rtsp-server`,
//! `appsrc`, `h264parse`, and `rtph264pay` plugins installed, plus a free TCP
//! port. None of that is present in the GPU-free CI, so the whole file is behind
//! the off-by-default `rtsp-server` feature *and* each test is `#[ignore]`d with
//! a reason — run it on a GStreamer-equipped runner with:
//!
//! ```text
//! cargo test -p multiview-output --features rtsp-server -- --ignored
//! ```
//!
//! The full client-pull assertion (an `ffprobe`/`gst-launch rtspsrc` reading
//! `rtsp://[::1]:<port>/<mount>` and checking codec/geometry + a gap-free
//! frame run, plus a second simultaneous client proving `set_shared(true)`
//! fan-out and a slow/abandoned client not stalling the others) is the
//! GStreamer-runner acceptance for OUT-2 and is sketched in the body — it
//! requires real encoded NALs and a network peer, which this scaffold marks as
//! the deferred live half.
#![cfg(feature = "rtsp-server")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_output::fanout::{EncodedPacket, PacketKind, PacketSink, RenditionId};
use multiview_output::rtsp_server::server::{RtspServerConfig, RtspServerHandle};
use multiview_output::rtsp_server::{BoundedPacketQueue, RtspCodec, RtspMount, RtspServerSink};

/// The server binds and accepts a real RTSP/1.0 client request sequence. The
/// client uses only `TcpStream`, so request dispatch is asserted independently
/// of any `GStreamer` client library.
///
/// Ignored by default: requires `GStreamer` + `gst-rtsp-server` plugins + a free
/// port. CI has no GStreamer-equipped leg yet (#141).
#[test]
#[ignore = "requires the GStreamer/gst-rtsp-server C stack + plugins (not in CI); run with --ignored on a gst-equipped runner"]
fn rtsp_server_serves_describe_setup_play_to_tcp_client() {
    let mount = RtspMount::new("program").unwrap();
    let config = RtspServerConfig {
        host: "[::1]".to_owned(),
        port: 8554,
        mount,
        codec: RtspCodec::H264,
        timebase: (1, 90000),
    };
    let queue: Arc<BoundedPacketQueue> = Arc::new(BoundedPacketQueue::new(8));
    let sink = RtspServerSink::with_queue("rtsp-program", Arc::clone(&queue));
    // Seed a complete keyframe before DESCRIBE. The media factory must have
    // decodable H.264 available while GStreamer prepares SDP and prerolls.
    let packet = Arc::new(EncodedPacket::new(
        RenditionId::new("program"),
        PacketKind::VideoKeyframe,
        multiview_core::encoded_packet::StreamKind::Video,
        false,
        0,
        0,
        3000,
        h264_bootstrap_access_unit().into_boxed_slice(),
    ));
    sink.deliver(&packet);
    let handle = RtspServerHandle::start_with_queue(config, queue).expect("start RTSP server");
    let client = TcpStream::connect("[::1]:8554").unwrap();
    let mut client = RtspTestClient::new(client);
    client
        .stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    client
        .stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut cseq = 1;
    let options = send_request(&mut client, handle.served_url(), "OPTIONS", cseq, None);
    assert!(
        options.starts_with("RTSP/1.0 200"),
        "OPTIONS response: {options}"
    );
    cseq += 1;

    let missing = send_request(
        &mut client,
        "rtsp://[::1]:8554/not-mounted",
        "DESCRIBE",
        cseq,
        Some("Accept: application/sdp\r\n"),
    );
    assert!(
        missing.starts_with("RTSP/1.0 404"),
        "missing mount response: {missing}"
    );
    cseq += 1;

    let describe = send_request(
        &mut client,
        handle.served_url(),
        "DESCRIBE",
        cseq,
        Some("Accept: application/sdp\r\n"),
    );
    assert!(
        describe.starts_with("RTSP/1.0 200"),
        "DESCRIBE response: {describe}"
    );
    assert!(
        describe.contains("Content-Type: application/sdp"),
        "DESCRIBE headers: {describe}"
    );
    assert!(describe.contains("m=video"), "SDP body: {describe}");
    cseq += 1;

    let setup = send_request(
        &mut client,
        handle.served_url(),
        "SETUP",
        cseq,
        Some("Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n"),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "SETUP response: {setup}");
    let session = response_header(&setup, "Session").expect("SETUP has Session header");
    cseq += 1;

    assert!(
        !session.is_empty(),
        "SETUP Session header must not be empty"
    );
    let play = send_request(
        &mut client,
        handle.served_url(),
        "PLAY",
        cseq,
        Some(&format!("Session: {session}\r\n")),
    );
    assert!(play.starts_with("RTSP/1.0 200"), "PLAY response: {play}");
    let rtp_info = response_header(&play, "RTP-Info").expect("PLAY response has RTP-Info");
    let fields: Vec<_> = rtp_info.split(';').collect();
    assert!(
        fields.iter().any(|field| field.starts_with("url=")),
        "RTP-Info URL: {rtp_info}"
    );
    assert!(
        fields
            .iter()
            .any(|field| field.starts_with("seq=") && field[4..].parse::<u16>().is_ok()),
        "RTP-Info sequence: {rtp_info}"
    );
    assert!(
        fields
            .iter()
            .any(|field| field.starts_with("rtptime=") && field[8..].parse::<u32>().is_ok()),
        "RTP-Info timestamp: {rtp_info}"
    );

    // Repeat after PLAY, and accept legal RTCP on channel 1 before RTP on 0.
    // The initial bootstrap packet may also be buffered before PLAY; this test
    // only establishes that valid RTP is delivered after PLAY, not its AU epoch.
    sink.deliver(&packet);
    let (channel, rtp) = client.read_interleaved_rtp(Duration::from_secs(3));
    assert_eq!(channel, 0, "negotiated RTP channel");
    assert!(rtp.len() > 12, "RTP packet length: {}", rtp.len());
    assert_eq!(rtp[0] >> 6, 2, "RTP version");
    assert_eq!(rtp[1] & 0x7f, 96, "RTP payload type");
    drop(handle);
}

/// Baseline 320x240 CAVLC AU generated by libx264; contains SPS, PPS and IDR.
fn h264_bootstrap_access_unit() -> Vec<u8> {
    const SPS: &[u8] = &[
        0x67, 0x42, 0xc0, 0x0d, 0xda, 0x05, 0x07, 0xec, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40,
        0x00, 0x00, 0x0f, 0x03, 0xc5, 0x0a, 0xa8,
    ];
    const PPS: &[u8] = &[0x68, 0xce, 0x0f, 0xc8];
    const IDR: &[u8] = &[
        0x65, 0x88, 0x84, 0x3a, 0x0c, 0x60, 0x01, 0x42, 0x03, 0x22, 0x10, 0x83,
    ];
    let mut access_unit = Vec::new();
    for nal in [SPS, PPS, IDR] {
        access_unit.extend_from_slice(&[0, 0, 0, 1]);
        access_unit.extend_from_slice(nal);
    }
    access_unit
}

struct RtspTestClient {
    stream: TcpStream,
    received: Vec<u8>,
}

impl RtspTestClient {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            received: Vec::new(),
        }
    }

    fn receive_exact(&mut self, length: usize, deadline: Instant) -> Vec<u8> {
        let previous_timeout = self.stream.read_timeout().expect("get RTSP read timeout");
        let result = (|| {
            while self.received.len() < length {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for RTP on channel 0"
                );
                let read_timeout = previous_timeout.map_or(remaining, |prior| prior.min(remaining));
                self.stream
                    .set_read_timeout(Some(read_timeout))
                    .expect("set RTSP read timeout");
                let mut buf = [0_u8; 2048];
                let count = match self.stream.read(&mut buf) {
                    Ok(count) => count,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(error) => panic!("reading RTSP interleaved data failed: {error}"),
                };
                assert_ne!(count, 0, "server closed RTSP stream");
                self.received.extend_from_slice(&buf[..count]);
            }
            self.received.drain(..length).collect()
        })();
        self.stream
            .set_read_timeout(previous_timeout)
            .expect("restore RTSP read timeout");
        result
    }

    fn read_interleaved_rtp(&mut self, timeout: Duration) -> (u8, Vec<u8>) {
        let deadline = Instant::now() + timeout;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for RTP on channel 0"
            );
            let header = self.receive_exact(4, deadline);
            assert_eq!(header[0], b'$', "expected interleaved frame");
            let length = u16::from_be_bytes([header[2], header[3]]) as usize;
            let payload = self.receive_exact(length, deadline);
            if header[1] == 0 {
                return (header[1], payload);
            }
            assert_eq!(header[1], 1, "unexpected interleaved channel");
        }
    }
}

fn send_request(
    client: &mut RtspTestClient,
    url: &str,
    method: &str,
    cseq: u32,
    headers: Option<&str>,
) -> String {
    let deadline = Instant::now() + Duration::from_secs(3);
    let header = headers.unwrap_or("");
    client
        .stream
        .set_write_timeout(Some(deadline.saturating_duration_since(Instant::now())))
        .unwrap();
    write!(
        client.stream,
        "{method} {url} RTSP/1.0\r\nCSeq: {cseq}\r\n{header}\r\n"
    )
    .unwrap();
    loop {
        if let Some(header_end) = client.received.windows(4).position(|w| w == b"\r\n\r\n") {
            let header_end = header_end + 4;
            let head = String::from_utf8_lossy(&client.received[..header_end]);
            let body_length = response_header(&head, "Content-Length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            if client.received.len() >= header_end + body_length {
                let bytes: Vec<_> = client.received.drain(..header_end + body_length).collect();
                return String::from_utf8_lossy(&bytes).into_owned();
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {method} response: {}",
            String::from_utf8_lossy(&client.received)
        );
        let mut buf = [0_u8; 2048];
        let count = match client.stream.read(&mut buf) {
            Ok(count) => count,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue
            }
            Err(error) => panic!("reading {method} response failed: {error}"),
        };
        assert_ne!(count, 0, "server closed before {method} response");
        client.received.extend_from_slice(&buf[..count]);
    }
}

fn response_header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    response.lines().find_map(|line| {
        line.split_once(':')
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    })
}
