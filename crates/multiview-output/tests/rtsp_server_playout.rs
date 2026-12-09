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
    let sdp = describe
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or("");
    let track_control = track_control_uri(sdp)
        .map(str::trim)
        .filter(|control| !control.is_empty() && *control != "*")
        .expect("SDP has nonempty video track control URI");
    let content_base = response_header(&describe, "Content-Base").unwrap_or(handle.served_url());
    let expected_url = match track_control {
        control if control.starts_with("rtsp://") => control.to_owned(),
        control if control.starts_with('/') => {
            let authority_end = handle
                .served_url()
                .get("rtsp://".len()..)
                .and_then(|rest| rest.find('/'))
                .map(|offset| offset + "rtsp://".len())
                .unwrap_or(handle.served_url().len());
            format!("{}{}", &handle.served_url()[..authority_end], control)
        }
        control => format!(
            "{}/{}",
            content_base.trim_end_matches('/'),
            control.trim_start_matches('/')
        ),
    };
    cseq += 1;

    let setup = send_request(
        &mut client,
        &expected_url,
        "SETUP",
        cseq,
        Some("Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n"),
    );
    assert!(setup.starts_with("RTSP/1.0 200"), "SETUP response: {setup}");
    let session_header = response_header(&setup, "Session").expect("SETUP has Session header");
    let session = session_header.split(';').next().unwrap_or("").trim();
    assert!(
        !session.is_empty(),
        "SETUP Session identifier must not be empty"
    );
    cseq += 1;

    let play = send_request(
        &mut client,
        handle.served_url(),
        "PLAY",
        cseq,
        Some(&format!("Session: {session}\r\n")),
    );
    assert!(play.starts_with("RTSP/1.0 200"), "PLAY response: {play}");
    let rtp_info = response_header(&play, "RTP-Info").expect("PLAY response has RTP-Info");
    let matching_entry = rtp_info
        .split(',')
        .find(|entry| rtp_info_entry_matches(entry, &expected_url));
    assert!(
        matching_entry.is_some(),
        "RTP-Info entry for expected track URL {expected_url} with valid seq and rtptime: {rtp_info}; Content-Base={content_base}; SDP={sdp}"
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

/// 16x16 Constrained Baseline AU generated by libx264; contains SPS, PPS and IDR.
fn h264_bootstrap_access_unit() -> Vec<u8> {
    include_bytes!("fixtures/rtsp-bootstrap.h264").to_vec()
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
                        self.stream.set_read_timeout(previous_timeout).unwrap();
                        continue;
                    }
                    Err(error) => {
                        self.stream.set_read_timeout(previous_timeout).unwrap();
                        panic!("reading RTSP interleaved data failed: {error}");
                    }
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

fn rtp_info_entry_matches(entry: &str, expected_url: &str) -> bool {
    let mut url_matches = false;
    let mut sequence = false;
    let mut timestamp = false;
    for field in entry.split(';').map(str::trim) {
        if let Some(value) = field.strip_prefix("url=") {
            url_matches = value.trim() == expected_url;
        } else if let Some(value) = field.strip_prefix("seq=") {
            sequence = value.parse::<u16>().is_ok();
        } else if let Some(value) = field.strip_prefix("rtptime=") {
            timestamp = value.parse::<u32>().is_ok();
        }
    }
    url_matches && sequence && timestamp
}

fn track_control_uri(sdp: &str) -> Option<&str> {
    let mut in_video = false;
    for line in sdp.lines().map(str::trim) {
        if line.starts_with("m=") {
            in_video = line.starts_with("m=video ");
        } else if in_video {
            if let Some(control) = line.strip_prefix("a=control:") {
                return Some(control);
            }
        }
    }
    None
}

#[cfg(test)]
mod helper_tests {
    use super::{rtp_info_entry_matches, track_control_uri};

    #[test]
    fn rtp_info_requires_expected_url_and_same_entry_numbers() {
        assert!(rtp_info_entry_matches(
            "url=rtsp://[::1]:8554/program/stream=0;seq=7;rtptime=11",
            "rtsp://[::1]:8554/program/stream=0"
        ));
        assert!(!rtp_info_entry_matches(
            "url=rtsp://[::1]:8554/program;seq=7;rtptime=11",
            "rtsp://[::1]:8554/program/stream=0"
        ));
        assert!(!rtp_info_entry_matches(
            "url=rtsp://[::1]:8554/program/stream=0;seq=bad;rtptime=11",
            "rtsp://[::1]:8554/program/stream=0"
        ));
        assert!(!rtp_info_entry_matches(
            "url=rtsp://[::1]:8554/program/stream=0;seq=7;rtptime=11,url=rtsp://other;seq=8;rtptime=12",
            "rtsp://[::1]:8554/program"
        ));
    }

    #[test]
    fn track_control_uses_video_media_control() {
        let sdp =
            "m=audio 0 RTP/AVP 0\na=control:audio\nm=video 0 RTP/AVP 96\na=control:video-track\n";
        assert_eq!(track_control_uri(sdp), Some("video-track"));
        assert_eq!(
            track_control_uri("m=video 0 RTP/AVP 96\na=control:*\n"),
            Some("*")
        );
        assert_eq!(
            track_control_uri("m=video 0 RTP/AVP 96\na=control:\n"),
            Some("")
        );
        assert_eq!(track_control_uri("m=video 0 RTP/AVP 96\n"), None);
    }
}

fn write_all_deadline(
    stream: &mut TcpStream,
    mut bytes: &[u8],
    deadline: Instant,
) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "request write deadline elapsed",
            ));
        }
        stream.set_write_timeout(Some(remaining))?;
        match stream.write(bytes) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "RTSP request write returned zero",
                ))
            }
            Ok(count) => bytes = &bytes[count..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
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
    let request = format!("{method} {url} RTSP/1.0\r\nCSeq: {cseq}\r\n{header}\r\n");
    write_all_deadline(&mut client.stream, request.as_bytes(), deadline)
        .unwrap_or_else(|error| panic!("writing {method} request failed: {error}"));
    loop {
        if let Some(header_end) = client.received.windows(4).position(|w| w == b"\r\n\r\n") {
            let header_end = header_end + 4;
            let head = String::from_utf8_lossy(&client.received[..header_end]);
            let body_length = response_header(&head, "Content-Length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);
            if client.received.len() >= header_end + body_length {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {method} response: {}",
                    String::from_utf8_lossy(&client.received)
                );
                let bytes: Vec<_> = client.received.drain(..header_end + body_length).collect();
                return String::from_utf8_lossy(&bytes).into_owned();
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {method} response: {}",
            String::from_utf8_lossy(&client.received)
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for {method} response"
        );
        let previous_timeout = client.stream.read_timeout().unwrap();
        let read_timeout = previous_timeout.map_or(remaining, |prior| prior.min(remaining));
        client.stream.set_read_timeout(Some(read_timeout)).unwrap();
        let mut buf = [0_u8; 2048];
        let count = match client.stream.read(&mut buf) {
            Ok(count) => count,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut =>
            {
                client.stream.set_read_timeout(previous_timeout).unwrap();
                continue;
            }
            Err(error) => {
                client.stream.set_read_timeout(previous_timeout).unwrap();
                panic!("reading {method} response failed: {error}");
            }
        };
        client.stream.set_read_timeout(previous_timeout).unwrap();
        assert_ne!(count, 0, "server closed before {method} response");
        client.received.extend_from_slice(&buf[..count]);
    }
}

fn response_header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    let header = response
        .split_once("\r\n\r\n")
        .map_or(response, |(head, _)| head);
    header.lines().skip(1).find_map(|line| {
        line.split_once(':')
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    })
}
