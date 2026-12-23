//! Demuxer interrupt + `rw_timeout` (GP-0, ADR-0030 §4 recovery teardown).
//!
//! A guarded passthrough that loses its live input must be able to **tear down a
//! wedged demuxer** so recovery can reconnect. Today `Demuxer::open` opens bare:
//! no `AVIOInterruptCB`, no `rw_timeout`, so a stalled live TCP/RTSP/SRT/UDP read
//! blocks `avformat_open_input` / `av_read_frame` forever and can never be
//! aborted. This suite proves [`Demuxer::open_with_interrupt`] aborts a blocked
//! read within the configured timeout instead of hanging.
//!
//! Gated behind the `ffmpeg` feature (needs libavformat). The socket path binds a
//! localhost `TcpListener` that accepts a connection then sleeps without ever
//! sending bytes — exactly the live-input wedge GP-0 must survive.
#![cfg(feature = "ffmpeg")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::Read;
use std::net::TcpListener;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use multiview_ffmpeg::demux::{DemuxOptions, Demuxer};

/// Bind a localhost listener and accept-then-stall: the accept loop reads nothing
/// and never writes, holding the connection open so the client's read blocks.
/// IPv6-first: binds the IPv6 loopback `[::1]` and returns a bracketed
/// `tcp://[::1]:PORT` URL (libav requires the brackets for an IPv6 literal).
fn spawn_black_hole_server() -> String {
    let listener = TcpListener::bind("[::1]:0").expect("bind IPv6 loopback ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    thread::spawn(move || {
        // Accept connections and hold them open without ever sending data.
        for mut s in listener.incoming().flatten() {
            // Park the connection: block on a read that never completes so the
            // socket stays open and the peer's read stalls. Keep the stream alive
            // by holding it in this scope; drop only on process exit.
            let mut buf = [0_u8; 1];
            let _ = s.read(&mut buf);
            thread::sleep(Duration::from_secs(30));
            drop(s);
        }
    });
    // `SocketAddr`'s Display already brackets an IPv6 host (`[::1]:PORT`), so the
    // libav URL is well-formed for both families.
    format!("tcp://{addr}")
}

#[test]
fn open_with_interrupt_aborts_a_black_holed_socket_within_the_timeout() {
    let url = spawn_black_hole_server();
    let opts = DemuxOptions::new().with_rw_timeout(Duration::from_millis(500));

    let start = Instant::now();
    let result = Demuxer::open_with_interrupt(Path::new(&url), &opts);
    let elapsed = start.elapsed();

    // The open must FAIL (the stream never delivers a header) and, crucially, it
    // must fail *promptly* — bounded by the timeout plus generous slack — rather
    // than blocking indefinitely on the wedged socket.
    assert!(
        result.is_err(),
        "opening a black-holed socket must not succeed"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "open must abort within the timeout, took {elapsed:?}"
    );
}

#[test]
fn open_with_interrupt_still_opens_a_healthy_local_file() {
    // The interrupt/timeout path must not regress the normal open of a finite,
    // already-available container. Generate a tiny LGPL clip and open it.
    let dir = tempfile::TempDir::new().unwrap();
    let clip = dir.path().join("av.mkv");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25",
            "-t",
            "1",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&clip)
        .status()
        .expect("spawn ffmpeg CLI");
    assert!(status.success(), "ffmpeg CLI must generate the clip");

    let opts = DemuxOptions::new().with_rw_timeout(Duration::from_secs(5));
    let demux = Demuxer::open_with_interrupt(&clip, &opts).expect("open healthy local file");
    let streams = demux.streams();
    assert!(
        !streams.is_empty(),
        "the clip must expose at least one stream"
    );
}

/// A parameters snapshot must not retain the input's native destructor. Otherwise
/// the input can close after Demuxer's interrupt callback state has been freed.
#[test]
#[cfg(target_os = "linux")]
fn audio_parameters_do_not_defer_interrupted_input_teardown() {
    let dir = tempfile::TempDir::new().unwrap();
    let clip = dir.path().join("ownership.wav");
    let samples = 4800_u32;
    let data_len = samples * 2;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend_from_slice(&48000_u32.to_le_bytes());
    wav.extend_from_slice(&96000_u32.to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(44 + usize::try_from(data_len).unwrap(), 0);
    std::fs::write(&clip, wav).unwrap();

    let holds_file = || {
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == clip))
    };
    let opts = DemuxOptions::new().with_rw_timeout(Duration::from_secs(5));
    let demux = Demuxer::open_with_interrupt(&clip, &opts).expect("open PCM audio");
    let parameters = demux.stream_parameters(0).expect("audio parameters");
    assert!(
        holds_file(),
        "fixture must expose an open native file handle"
    );
    drop(demux);
    assert!(
        !holds_file(),
        "an owned parameters snapshot must not defer native input close beyond callback state"
    );
    let decoder = multiview_ffmpeg::StreamAudioDecoder::new(
        parameters,
        multiview_core::time::Rational::new(1, 48000),
    )
    .expect("snapshot remains valid after demuxer closes");
    assert_eq!(decoder.sample_rate(), 48000);
}

#[test]
fn read_packet_on_a_healthy_file_returns_packets_under_the_interrupt_path() {
    let dir = tempfile::TempDir::new().unwrap();
    let clip = dir.path().join("av.mkv");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25",
            "-t",
            "1",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&clip)
        .status()
        .expect("spawn ffmpeg CLI");
    assert!(status.success());

    let opts = DemuxOptions::new().with_rw_timeout(Duration::from_secs(5));
    let mut demux = Demuxer::open_with_interrupt(&clip, &opts).expect("open");
    let first = demux
        .read_packet()
        .expect("read without error")
        .expect("at least one packet");
    assert!(first.size() > 0, "the first packet must carry payload");
}

/// An RTSP server for one session that sends 60 ms of audio, enough for the
/// probe, and then goes silent. Reports each request
/// method it receives.
fn silent_rtsp_server() -> (String, std::sync::mpsc::Receiver<String>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = TcpListener::bind("[::1]:0").unwrap();
    let url = format!("rtsp://{}/live", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut lines = BufReader::new(conn.try_clone().unwrap()).lines();
        while let Some(Ok(request)) = lines.next() {
            let mut cseq = String::new();
            for header in lines.by_ref().map_while(Result::ok) {
                if header.is_empty() {
                    break;
                }
                if header.starts_with("CSeq") {
                    cseq = header;
                }
            }
            let method = request.split(' ').next().unwrap_or_default().to_owned();
            let sdp = "v=0\r\no=- 1 1 IN IP6 ::1\r\ns=t\r\nt=0 0\r\n\
                       m=audio 0 RTP/AVP 0\r\na=control:a\r\n";
            let (extra, body) = match method.as_str() {
                "DESCRIBE" => ("Content-Type: application/sdp\r\n", sdp),
                "SETUP" => (
                    "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: 1\r\n",
                    "",
                ),
                "OPTIONS" => ("Public: DESCRIBE, SETUP, PLAY, TEARDOWN\r\n", ""),
                _ => ("Session: 1\r\n", ""),
            };
            let _ = write!(
                conn,
                "RTSP/1.0 200 OK\r\n{cseq}\r\n{extra}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            if method == "PLAY" {
                for n in 0..3_u8 {
                    // Interleaved framing (channel 0, 172 bytes), RTP, 20 ms PCMU.
                    let mut packet = vec![b'$', 0, 0, 172, 0x80, 0, 0, n, 0, 0];
                    packet.extend_from_slice(&(u16::from(n) * 160).to_be_bytes());
                    packet.extend_from_slice(&[0, 0, 0, 1]);
                    packet.resize(4 + 172, 0xff);
                    let _ = conn.write_all(&packet);
                }
            }
            let _ = tx.send(method);
        }
    });
    (url, rx)
}

fn received(requests: &std::sync::mpsc::Receiver<String>, method: &str) -> bool {
    let end = Instant::now() + Duration::from_secs(5);
    while let Ok(got) = requests.recv_timeout(end.saturating_duration_since(Instant::now())) {
        if got == method {
            return true;
        }
    }
    false
}

/// #1031: a stop aborts a read that waits for media, and closing afterwards
/// still ends the session at the server. A camera that is not told keeps the
/// session until its own timeout, and many allow only a few.
#[test]
fn a_stop_aborts_the_read_and_still_ends_the_rtsp_session() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let (url, requests) = silent_rtsp_server();
    let stop = Arc::new(AtomicBool::new(false));
    let mut options = ffmpeg_next::Dictionary::new();
    options.set("rtsp_transport", "tcp");
    let mut input = multiview_ffmpeg::StoppableInput::open(&url, options, &stop).unwrap();
    assert!(received(&requests, "PLAY"));

    let raise = Arc::clone(&stop);
    let raised = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        raise.store(true, Ordering::Release);
        Instant::now()
    });
    let mut packet = ffmpeg_next::codec::packet::Packet::empty();
    // The packets sent, then a blocked read.
    while packet.read(&mut input).is_ok() {}
    let took = raised.join().unwrap().elapsed();
    assert!(
        took < Duration::from_secs(2),
        "the read ended after {took:?}"
    );

    drop(input);
    assert!(received(&requests, "TEARDOWN"), "the session was not ended");
}

/// The same for the [`Demuxer`] the audio rail and media players read with.
#[test]
fn a_cancelled_demuxer_still_ends_the_rtsp_session() {
    use multiview_ffmpeg::demux::CancelToken;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let (url, requests) = silent_rtsp_server();
    let stop = Arc::new(AtomicBool::new(false));
    let options = DemuxOptions::new()
        .with_rw_timeout(Duration::from_secs(20))
        .with_options(&[("rtsp_transport", "tcp")]);
    let token = CancelToken::new(Arc::default(), 0, Arc::clone(&stop));
    let started = Instant::now();
    let mut demux = Demuxer::open_cancellable(Path::new(&url), &options, token).unwrap();
    assert!(received(&requests, "PLAY"));
    stop.store(true, Ordering::Release);
    while demux.read_packet().is_ok() {}
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the stop ended it"
    );
    drop(demux);
    assert!(received(&requests, "TEARDOWN"), "the session was not ended");
}
