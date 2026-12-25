//! One segment request that hangs must not end the sound of a live source (#734).
//! Without any answer it is given up after a few seconds and made again. If the
//! answer stops half way, the rest of that segment is skipped.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use multiview_ffmpeg::{AudioFileDecoder, FfmpegError};

/// The segment whose first request hangs.
const HUNG: &str = "/seg1.ts";

fn body(path: &str) -> Option<&'static [u8]> {
    Some(match path {
        "/audio.m3u8" => include_bytes!("fixtures/hls-http-persistence/audio.m3u8"),
        "/seg0.ts" => include_bytes!("fixtures/hls-http-persistence/seg0.ts"),
        "/seg1.ts" => include_bytes!("fixtures/hls-http-persistence/seg1.ts"),
        "/seg2.ts" => include_bytes!("fixtures/hls-http-persistence/seg2.ts"),
        _ => return None,
    })
}

/// Answer one request. The first one for [`HUNG`] gets `sent` bytes of the segment,
/// or no answer at all, and is then held open until the client goes away.
fn answer(
    stream: TcpStream,
    seen: &Mutex<Vec<String>>,
    sent: Option<usize>,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line)?;
    let path = line.split(' ').nth(1).unwrap_or("").to_owned();
    while line != "\r\n" {
        line.clear();
        if stream.read_line(&mut line)? == 0 {
            return Ok(());
        }
    }
    let first = {
        let mut seen = seen.lock().expect("request log");
        seen.push(path.clone());
        seen.iter().filter(|earlier| **earlier == path).count() == 1
    };
    let hangs = first && path == HUNG;
    if hangs && sent.is_none() {
        line.clear();
        stream.read_line(&mut line)?;
        return Ok(());
    }
    let (status, data) = body(&path).map_or(("404 Not Found", &[][..]), |data| ("200 OK", data));
    write!(
        stream.get_mut(),
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        data.len()
    )?;
    if let Some(part) = sent.filter(|_| hangs).and_then(|sent| data.get(..sent)) {
        stream.get_mut().write_all(part)?;
        line.clear();
        stream.read_line(&mut line)?;
        return Ok(());
    }
    stream.get_mut().write_all(data)
}

/// Play the three segments, about a third of a second each. Returns the frames
/// heard, how often [`HUNG`] was requested, and a summary.
fn play(sent: Option<usize>) -> (usize, usize, String) {
    let listener = TcpListener::bind("[::1]:0").expect("bind IPv6 loopback");
    let url = format!(
        "http://{}/audio.m3u8",
        listener.local_addr().expect("loopback address")
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = Arc::clone(&log);
            thread::spawn(move || answer(stream, &log, sent));
        }
    });

    let started = Instant::now();
    let (mut frames, mut damaged) = (0, 0);
    let result = AudioFileDecoder::open_live(Path::new(&url), 48_000, 1).and_then(|mut decoder| {
        loop {
            match decoder.next_block() {
                Ok(Some(block)) => frames += block.frame_count(),
                Ok(None) => return Ok(()),
                // The packet at the cut is damaged. The live sound loop skips
                // such errors too, and ends only after 32 in a row.
                Err(FfmpegError::Decode(_)) if damaged < 32 => damaged += 1,
                Err(error) => return Err(error),
            }
        }
    });
    let took = started.elapsed();
    let requests = seen.lock().expect("request log").clone();
    let summary = format!("{frames} frames in {took:?}: {result:?}; {requests:?}");
    assert!(result.is_ok(), "the read goes on; {summary}");
    assert!(took < Duration::from_secs(15), "and in time; {summary}");
    let asked = requests.iter().filter(|path| *path == HUNG).count();
    (frames, asked, summary)
}

#[test]
fn a_segment_request_without_an_answer_is_made_again() {
    let (frames, asked, summary) = play(None);
    assert_eq!(asked, 2, "{summary}");
    assert!(frames > 40_000, "no segment is lost; {summary}");
}

#[test]
fn a_segment_that_stops_half_way_costs_only_its_rest() {
    let (frames, asked, summary) = play(Some(1_000));
    assert_eq!(asked, 1, "{summary}");
    assert!(
        (28_000..40_000).contains(&frames),
        "the segments around it are there; {summary}"
    );
}
