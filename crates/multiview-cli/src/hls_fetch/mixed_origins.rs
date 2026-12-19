//! Same deterministic input on either side of the HLS admission changes.
use super::{HlsFetcher, RequestHeaders};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{atomic::AtomicBool, Arc};
use std::time::{Duration, Instant};

const SOURCES: usize = 16;
const WAIT: Duration = Duration::from_secs(15);
const SMALL: usize = 32768;

fn size(id: usize, seq: usize, large: usize) -> usize {
    match (id, seq) {
        (0, 0) => large,
        (1..=3, _) => 128 * 1024,
        _ => SMALL,
    }
}
fn marker(id: usize, seq: usize) -> u8 {
    u8::try_from(3 * id + seq + 1).unwrap()
}

fn reply(mut socket: TcpStream, id: usize, large: usize) -> (usize, usize) {
    socket.set_read_timeout(Some(WAIT)).unwrap();
    socket.set_write_timeout(Some(WAIT)).unwrap();
    let mut reader = BufReader::new(&socket);
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let path = first.split_whitespace().nth(1).unwrap();
    let mut range = None;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line.trim().is_empty() {
            break;
        }
        if let Some(v) = line
            .trim()
            .to_ascii_lowercase()
            .strip_prefix("range: bytes=")
        {
            let (a, b) = v.split_once('-').unwrap();
            range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
        }
    }
    if path == "/live.m3u8" {
        let text="#EXTM3U\n#EXT-X-TARGETDURATION:30\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:30,\n0.ts\n#EXTINF:30,\n1.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:30,\n2.ts\n";
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        )
        .unwrap();
        return (0, 0);
    }
    let seq = path
        .trim_start_matches('/')
        .trim_end_matches(".ts")
        .parse::<usize>()
        .unwrap();
    assert!(seq < 3);
    let len = size(id, seq, large);
    if id == 15 {
        std::thread::sleep(Duration::from_millis(50));
    }
    let (start, end) = range.unwrap();
    let n = if id >= 4 {
        write!(socket, "HTTP/1.1 200 OK\r\n").unwrap();
        len
    } else {
        let last = end.min(len - 1);
        write!(
            socket,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{last}/{len}\r\n"
        )
        .unwrap();
        last - start + 1
    };
    write!(socket, "Content-Length: {n}\r\nConnection: close\r\n\r\n").unwrap();
    let chunk = [marker(id, seq); 8192];
    let mut left = n;
    while left != 0 {
        let part = left.min(chunk.len());
        socket.write_all(chunk.get(..part).unwrap()).unwrap();
        left -= part;
    }
    (1, n)
}

fn serve(listener: &TcpListener, id: usize, large: usize, stop: &AtomicBool) -> (usize, usize) {
    use std::sync::atomic::Ordering;
    listener.set_nonblocking(true).unwrap();
    let mut totals = (0, 0);
    let until = Instant::now() + WAIT;
    while !stop.load(Ordering::Acquire) && Instant::now() < until {
        match listener.accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(false).unwrap();
                let (gets, bytes) = reply(socket, id, large);
                totals.0 += gets;
                totals.1 += bytes;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
    totals
}

fn request(url: &str) -> BufReader<TcpStream> {
    let url = url::Url::parse(url).unwrap();
    let mut socket =
        TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, url.port().unwrap())).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        socket,
        "GET {} HTTP/1.1\r\nHost: [::1]\r\nConnection: close\r\n\r\n",
        url.path()
    )
    .unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 200"), "{line}");
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line.trim().is_empty() {
            return reader;
        }
    }
}

fn run(id: usize, large: usize, ready: &std::sync::mpsc::Receiver<()>) -> (u128, usize, usize) {
    let listener = TcpListener::bind("[::1]:0").unwrap();
    let url = format!("http://{}/live.m3u8", listener.local_addr().unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let server = std::thread::spawn(move || serve(&listener, id, large, &flag));
    ready.recv_timeout(WAIT).unwrap();
    let start = Instant::now();
    let fetcher = HlsFetcher::start_private(
        &format!("mixed-{id}"),
        &url,
        &RequestHeaders::default(),
        &stop,
    )
    .unwrap();
    let startup = start.elapsed().as_micros();
    let local = fetcher.local_url();
    while fetcher.shared.segment(2).is_none() {
        assert!(start.elapsed() < WAIT);
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut manifest = String::new();
    request(local).read_to_string(&mut manifest).unwrap();
    let mut next = 0;
    let mut gap = false;
    for line in manifest.lines() {
        if line == "#EXT-X-DISCONTINUITY" {
            assert!(!gap);
            gap = true;
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        assert_eq!(gap, next == 2);
        gap = false;
        let segment = url::Url::parse(local).unwrap().join(line).unwrap();
        let mut reader = request(segment.as_str());
        if id == 0 && next == 0 {
            std::thread::sleep(Duration::from_millis(250));
        }
        let mut buf = [0; 16384];
        let mut delivered = 0;
        loop {
            let n = reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            assert!(buf.get(..n).unwrap().iter().all(|&b| b == marker(id, next)));
            delivered += n;
        }
        assert_eq!(delivered, size(id, next, large));
        next += 1;
    }
    assert_eq!(next, 3);
    let weak = Arc::downgrade(&fetcher.shared);
    drop(fetcher);
    stop.store(true, std::sync::atomic::Ordering::Release);
    let (gets, bytes) = server.join().unwrap();
    assert_eq!(bytes, (0..3).map(|seq| size(id, seq, large)).sum::<usize>());
    let until = Instant::now() + WAIT;
    while weak.strong_count() != 0 {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    (startup, gets, bytes)
}

#[test]
fn mixed_origin_continuity() {
    let census = std::env::var_os("MULTIVIEW_HLS_CENSUS").is_some();
    let large = if census {
        64 * 1024 * 1024
    } else {
        4 * 1024 * 1024
    };
    for round in 0..if census { 5 } else { 2 } {
        let start = Instant::now();
        let mut results = std::thread::scope(|scope| {
            let mut senders = Vec::new();
            let handles: Vec<_> = (0..SOURCES)
                .map(|id| {
                    let (tx, rx) = std::sync::mpsc::channel();
                    senders.push(tx);
                    scope.spawn(move || run(id, large, &rx))
                })
                .collect();
            for tx in senders {
                tx.send(()).unwrap();
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        let gets = results.iter().map(|r| r.1).sum::<usize>();
        let bytes = results.iter().map(|r| r.2).sum::<usize>();
        assert_eq!(gets, 108);
        results.sort_unstable();
        eprintln!("mixed round={round} media_gets={gets} bytes={bytes} startup_us_p50={} startup_us_max={} elapsed_ms={}",results.get(7).expect("median").0,results.last().unwrap().0,start.elapsed().as_millis());
    }
}
