//! Exercise HLS HTTP connection reuse on the wire, not just the option dictionary.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::expect_used)]

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use multiview_ffmpeg::audio_file::LIVE_READ_TIMEOUT;
use multiview_ffmpeg::{AudioFileDecoder, CancelToken, DemuxOptions};

const RATE: u32 = 48_000;
// Three segments exceed libav's two connections when it prefetches over HTTP/1.1.
const SEGMENT_PATHS: [&str; 3] = ["/seg0.ts", "/seg1.ts", "/seg2.ts"];
const PLAYLIST_PATH: &str = "/audio.m3u8";

fn body(path: &str) -> Option<&'static [u8]> {
    Some(match path {
        PLAYLIST_PATH => include_bytes!("fixtures/hls-http-persistence/audio.m3u8"),
        "/seg0.ts" => include_bytes!("fixtures/hls-http-persistence/seg0.ts"),
        "/seg1.ts" => include_bytes!("fixtures/hls-http-persistence/seg1.ts"),
        "/seg2.ts" => include_bytes!("fixtures/hls-http-persistence/seg2.ts"),
        _ => return None,
    })
}

fn serve_connection(stream: TcpStream) -> io::Result<Vec<String>> {
    // macOS gives an accepted socket the listener's non-blocking mode, so
    // reads would return WouldBlock before the client sends. Force blocking
    // reads; the timeouts below bound every wait.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    let mut requests = Vec::new();
    loop {
        line.clear();
        if stream.read_line(&mut line)? == 0 {
            return Ok(requests);
        }
        let path = line.split_ascii_whitespace().nth(1).unwrap_or("");
        let data = body(path);
        requests.push(path.to_owned());

        let mut close = false;
        loop {
            line.clear();
            if stream.read_line(&mut line)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("connection") {
                    close = value.trim().eq_ignore_ascii_case("close");
                }
            }
        }

        let (status, data) = match data {
            Some(data) => ("200 OK", data),
            None => ("404 Not Found", &[][..]),
        };
        let connection = if close { "close" } else { "keep-alive" };
        write!(
            stream.get_mut(),
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: {connection}\r\n\r\n",
            data.len()
        )?;
        stream.get_mut().write_all(data)?;
        if close {
            return Ok(requests);
        }
    }
}

fn play(
    open: impl FnOnce(&Path) -> multiview_ffmpeg::Result<AudioFileDecoder>,
) -> (usize, Vec<Vec<String>>) {
    // IPv6-first: loopback is [::1] (repo rule), not 127.0.0.1.
    let listener = TcpListener::bind("[::1]:0").expect("bind IPv6 loopback");
    let url = format!(
        "http://{}{PLAYLIST_PATH}",
        listener.local_addr().expect("loopback address")
    );
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");

    thread::scope(|scope| {
        let (stop, shutdown) = mpsc::channel::<()>();
        let server = scope.spawn(move || {
            thread::scope(|connections| {
                let mut workers = Vec::new();
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            workers.push(connections.spawn(move || serve_connection(stream)));
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            if shutdown.recv_timeout(Duration::from_millis(5))
                                == Err(mpsc::RecvTimeoutError::Disconnected)
                            {
                                break;
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
                workers
                    .into_iter()
                    .map(|worker| worker.join().expect("HTTP connection thread"))
                    .collect::<io::Result<Vec<_>>>()
            })
        });
        let frames = {
            let mut decoder = open(Path::new(&url)).expect("open same-host HLS audio");
            let mut frames = 0;
            while let Some(block) = decoder.next_block().expect("decode same-host HLS audio") {
                frames += block.frame_count();
            }
            frames
        };
        drop(stop);
        let requests = server
            .join()
            .expect("HTTP server thread")
            .expect("serve HLS");
        (frames, requests)
    })
}

fn segment_request_count(connection: &[String]) -> usize {
    connection
        .iter()
        .filter(|path| SEGMENT_PATHS.contains(&path.as_str()))
        .count()
}

#[test]
fn live_hls_http_persistence_changes_same_host_connections() {
    let (live_frames, live_requests) = play(|path| AudioFileDecoder::open_live(path, RATE, 1));
    let (control_frames, control_requests) = play(|path| {
        // Use the same decoder and libav open/probe helper, but leave
        // http_persistent at libav's default. Do not set it to 1 explicitly.
        let options = DemuxOptions::new()
            .with_rw_timeout(LIVE_READ_TIMEOUT)
            .with_options(&[
                ("strict", "normal"),
                ("seg_max_retry", "8"),
                ("protocol_whitelist", "file,http,https,tcp,tls,crypto,data"),
                ("extension_picky", "0"),
            ]);
        let token = CancelToken::new(Arc::default(), 0, Arc::default());
        AudioFileDecoder::open_cancellable(path, RATE, 1, &options, token)
    });

    assert!(
        live_frames > 32_000,
        "only {live_frames} audio frames decoded"
    );
    assert_eq!(
        live_frames, control_frames,
        "both cases decode the same audio length"
    );
    for path in SEGMENT_PATHS {
        assert!(
            live_requests.iter().flatten().any(|seen| seen == path),
            "live open did not fetch {path}: {live_requests:?}"
        );
        assert!(
            control_requests.iter().flatten().any(|seen| seen == path),
            "control did not fetch {path}: {control_requests:?}"
        );
    }
    assert!(
        live_requests
            .iter()
            .all(|socket| segment_request_count(socket) <= 1),
        "production HLS reused a segment TCP connection: {live_requests:?}"
    );
    assert!(
        control_requests
            .iter()
            .any(|socket| segment_request_count(socket) > 1),
        "default libav HLS did not reuse a segment TCP connection: {control_requests:?}"
    );
}
