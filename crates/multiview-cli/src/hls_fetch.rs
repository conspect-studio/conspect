//! Live HLS segment fetcher: parallel byte-range downloads, served to libav
//! from memory over loopback.
//!
//! libav's HLS demuxer fetches one segment at a time over one TCP connection.
//! On a lossy, high-RTT path (mda001 → cnn-usa: ~300 ms RTT, ~5 % loss) one TCP
//! flow delivers only ~30–60 KB/s, i.e. 0.2–0.4x real time for a 780 KB / 5.6 s
//! segment. No buffer can hide a source that is delivered slower than it plays.
//! This module fetches each segment as several parallel `Range` requests (whole
//! GETs when the origin does not support ranges), keeps the next segments in
//! flight, retries, and republishes completed segments in an in-memory media
//! playlist served on `[::1]` so the unchanged libav demuxer reads them at
//! memory speed.
//!
//! Control/IO plane only: every thread here is a network or loopback-server
//! thread. Nothing touches the output clock or blocks the data plane
//! (invariants #1/#10). Memory is bounded: at most [`WINDOW`] segments are kept.

use multiview_clocksys::SpawnAs as _;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

mod download_pool;
mod encryption;
#[cfg(test)]
mod mixed_origins;
use download_pool::{Pool, Turns};

/// Set (to anything) to disable the fetcher: live HLS opens the origin with
/// libav directly, as before. An operator escape hatch.
pub const DISABLE_ENV: &str = "MULTIVIEW_DISABLE_HLS_FETCH";

/// Comma-separated source IDs whose relay should fetch each segment with one
/// whole GET instead of a probe and parallel range GETs. Other sources retain
/// the default range strategy. Consecutive whole segments can still overlap.
const WHOLE_SEGMENT_SOURCES_ENV: &str = "MULTIVIEW_HLS_WHOLE_SEGMENT_SOURCES";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SegmentMode {
    Parallel,
    Whole,
}

impl SegmentMode {
    fn for_source(id: &str, whole_sources: &str) -> Self {
        if whole_sources
            .split(',')
            .map(str::trim)
            .any(|entry| !entry.is_empty() && entry == id)
        {
            Self::Whole
        } else {
            Self::Parallel
        }
    }
}

/// Completed segments kept for the local playlist (bounded memory).
const WINDOW: usize = 8;
/// Longest accepted request or header line, terminator included.
const MAX_LINE_BYTES: usize = 8 * 1024;
/// Most header lines accepted in one request.
const MAX_HEADERS: usize = 64;
/// Most bytes accepted in one request head.
const MAX_HEAD_BYTES: usize = 32 * 1024;
/// How long a whole request head may take once its first byte arrives.
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
/// How long a keep-alive connection may sit between requests.
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Socket timeout slice, which bounds how late shutdown is noticed.
const IO_POLL: Duration = Duration::from_millis(100);
/// Concurrent loopback connections per source. libav holds a playlist and a
/// segment connection per rail, so this leaves room for reconnect overlap.
const MAX_CONNECTIONS: usize = 16;
const PROCESS_CONNECTIONS: usize = 256;
static ACTIVE_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);
const READER_BYTES: usize = 256 * 1024 * 1024;
const PROCESS_READER_BYTES: usize = 1024 * 1024 * 1024;
static ACTIVE_READER_BYTES: AtomicUsize = AtomicUsize::new(0);
/// How long a response may go with no byte accepted by the socket. A paced
/// demuxer legitimately stops reading for a while, so this is not tight.
const WRITE_STALL: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(30)
};
/// Hard limit on one response, so a trickling reader cannot pin a segment.
const RESPONSE_DEADLINE: Duration = if cfg!(test) {
    Duration::from_secs(4)
} else {
    Duration::from_secs(120)
};
/// Largest single socket write, which bounds how late shutdown is noticed.
const WRITE_CHUNK: usize = 64 * 1024;
/// The refusal for a connection over [`MAX_CONNECTIONS`].
const TOO_MANY_CONNECTIONS: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
/// Most unread bytes discarded after a refusal.
const REFUSAL_DRAIN_BYTES: usize = 256 * 1024;
/// Longest time spent discarding input after a refusal.
const REFUSAL_DRAIN_DEADLINE: Duration = Duration::from_secs(1);
/// The refusal for a request head over its bounds.
const HEAD_TOO_LARGE: &[u8] =
    b"HTTP/1.1 431 Request Header Fields Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
/// Segments fetched concurrently.
const IN_FLIGHT: usize = 3;
/// Parallel ranges per segment after the probe range.
const RANGE_PARTS: u64 = 6;
/// The first (probe) range: learns the size and whether ranges work.
const PROBE_BYTES: u64 = 64 * 1024;
/// Attempts per range / whole GET before the segment attempt fails.
const RANGE_ATTEMPTS: u32 = 4;
/// TCP connect timeout (origins on mda001 sometimes take 8 s to accept; fail
/// fast and retry rather than wait).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Upper bound for one HTTP call. Generous: a no-`Range` origin sends a whole
/// segment in one call at single-flow speed.
const CALL_TIMEOUT: Duration = Duration::from_secs(40);
/// Default pause after a 429/503 without a usable `Retry-After`, and the cap on
/// any pause, so a bad header cannot silence a source for long.
const THROTTLE_DEFAULT: Duration = Duration::from_secs(5);
const THROTTLE_MAX: Duration = Duration::from_secs(60);
/// Clean segments before parallelism steps back up one level.
const CLEAN_TO_RECOVER: u64 = 10;
/// Pause between probes of a listed segment that is not on the origin yet.
const RETRY_PAUSE_MAX_MS: u64 = 1_000;
/// The largest segment accepted.
const MAX_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
const PROCESS_DOWNLOADS: usize = 32;
const PROCESS_WINDOW_BYTES: usize = 1536 * 1024 * 1024;
static DOWNLOADS: AtomicUsize = AtomicUsize::new(0);
/// With nothing published for this long the origin counts as gone: the local
/// playlist answers 404, libav's read fails and `ingest_loop` reconnects. Without
/// this libav would poll a healthy loopback playlist forever.
const DEAD_ORIGIN: Duration = Duration::from_secs(30);
/// How long [`HlsFetcher::start`] waits for the first segment.
const FIRST_SEGMENT_DEADLINE: Duration = Duration::from_secs(40);

/// One media segment listed by the origin playlist.
#[derive(Clone, PartialEq)]
pub(crate) struct OriginSegment {
    base: Option<Arc<url::Url>>,
    key: Option<Arc<encryption::Key>>,
    /// Media sequence number.
    pub seq: u64,
    /// `#EXTINF` duration in seconds.
    pub duration: f64,
    /// Preceded by `#EXT-X-DISCONTINUITY`.
    pub discontinuity: bool,
    /// The URI as written (relative or absolute).
    pub uri: String,
}

/// The parts of a live media playlist the fetcher needs.
#[derive(Clone, PartialEq)]
pub(crate) struct OriginPlaylist {
    /// `#EXT-X-TARGETDURATION` in seconds.
    pub target_duration: f64,
    /// The listed segments, in order.
    pub segments: Vec<OriginSegment>,
    /// Bounded original manifest evidence; never inferred splice boundaries.
    pub cue_metadata: multiview_input::hls::PlaylistCueMetadata,
    /// Playlist timeline for the journal, without key or media URLs.
    pub text: Arc<str>,
}

impl std::fmt::Debug for OriginPlaylist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OriginPlaylist")
            .field("segments", &self.segments.len())
            .finish_non_exhaustive()
    }
}

/// Why a playlist cannot be fetched this way (the caller lets libav open the
/// origin directly instead).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unsupported {
    /// Not a playlist.
    NotAPlaylist,
    /// A master playlist (variant pinning happens before this).
    Master,
    /// `#EXT-X-ENDLIST`: not live.
    Vod,
    /// Encryption, init sections or byte-range segments.
    Feature(&'static str),
}

/// Without an effective origin, only clear playlists are safe to accept.
#[cfg(test)]
pub(crate) fn parse_media_playlist(text: &str) -> Result<OriginPlaylist, Unsupported> {
    parse_at(text, None)
}

fn parse_at(text: &str, base: Option<&url::Url>) -> Result<OriginPlaylist, Unsupported> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err(Unsupported::NotAPlaylist);
    }
    let mut target_duration = 0.0_f64;
    let mut seq = 0_u64;
    let mut sequence_seen = false;
    let mut duration: Option<f64> = None;
    let mut pending_segment = false;
    let mut discontinuity = false;
    let mut segments = Vec::new();
    let base = base.cloned().map(Arc::new);
    let mut key = None;
    let mut key_tags = 0_usize;
    let mut journal = String::from("#EXTM3U\n");
    for line in lines {
        // Match complete tag names, not future extensions with the same prefix.
        let tag = line.split([':', ' ', '\t']).next().unwrap_or_default();
        if tag != "#EXT-X-KEY" {
            journal.push_str(if line.starts_with('#') {
                line
            } else {
                "segment.ts"
            });
            journal.push('\n');
        }
        if let Some(v) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target_duration = v.trim().parse().unwrap_or(0.0);
        } else if tag == "#EXT-X-MEDIA-SEQUENCE" {
            // Only an omitted tag defaults to zero. Never alias an invalid
            // sequence to an earlier segment (also the implicit IV in HLS).
            let invalid = Unsupported::Feature("EXT-X-MEDIA-SEQUENCE");
            let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") else {
                return Err(invalid);
            };
            if sequence_seen
                || !segments.is_empty()
                || value.len() > 20
                || !value.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(invalid);
            }
            seq = value.parse().map_err(|_| invalid)?;
            sequence_seen = true;
        } else if let Some(v) = line.strip_prefix("#EXTINF:") {
            if pending_segment {
                return Err(Unsupported::Feature("incomplete media snapshot"));
            }
            pending_segment = true;
            duration = v.split(',').next().and_then(|d| d.trim().parse().ok());
        } else if line == "#EXT-X-DISCONTINUITY" {
            discontinuity = true;
        } else if line == "#EXT-X-ENDLIST" {
            return Err(Unsupported::Vod);
        } else if line.starts_with("#EXT-X-STREAM-INF") {
            return Err(Unsupported::Master);
        } else if line.starts_with("#EXT-X-SKIP:") {
            // Delta updates cannot prove membership absence without reconstruction.
            return Err(Unsupported::Feature("EXT-X-SKIP"));
        } else if line.starts_with("#EXT-X-MAP") {
            return Err(Unsupported::Feature("EXT-X-MAP"));
        } else if line.starts_with("#EXT-X-BYTERANGE") {
            return Err(Unsupported::Feature("EXT-X-BYTERANGE"));
        } else if tag == "#EXT-X-KEY" {
            // Bound expanded relative key URLs even with a long redirect base.
            key_tags += 1;
            if key_tags > 512 {
                return Err(Unsupported::Feature("too many EXT-X-KEY tags"));
            }
            key = encryption::parse(line, base.as_deref())?;
        } else if !line.starts_with('#') {
            pending_segment = false;
            segments.push(OriginSegment {
                base: base.clone(),
                key: key.clone(),
                seq,
                duration: duration.take().unwrap_or(target_duration),
                discontinuity: std::mem::take(&mut discontinuity),
                uri: line.to_owned(),
            });
            // Schedule must be able to represent the next unseen sequence.
            seq = seq
                .checked_add(1)
                .ok_or(Unsupported::Feature("EXT-X-MEDIA-SEQUENCE"))?;
        }
    }
    if segments.is_empty() || pending_segment {
        return Err(Unsupported::Feature("incomplete media snapshot"));
    }
    if target_duration <= 0.0 {
        target_duration = segments.iter().map(|s| s.duration).fold(0.0, f64::max);
    }
    Ok(OriginPlaylist {
        target_duration: target_duration.max(1.0),
        segments,
        cue_metadata: multiview_input::hls::MediaPlaylist::parse_cue_metadata(text).unwrap_or_else(
            |_| multiview_input::hls::PlaylistCueMetadata {
                rejected: 1,
                ..Default::default()
            },
        ),
        text: Arc::from(journal),
    })
}

/// Split `[start, total)` into at most `parts` contiguous inclusive ranges.
pub(crate) fn split_ranges(start: u64, total: u64, parts: u64) -> Vec<(u64, u64)> {
    if start >= total || parts == 0 {
        return Vec::new();
    }
    let len = total - start;
    let parts = parts.min(len);
    let base = len / parts;
    let extra = len % parts;
    let mut out = Vec::with_capacity(usize::try_from(parts).unwrap_or(0));
    let mut at = start;
    for i in 0..parts {
        let n = base + u64::from(i < extra);
        out.push((at, at + n - 1));
        at += n;
    }
    out
}

/// A 206 is evidence about one specific interval, not just a length.
fn content_range(value: &str) -> Option<(u64, u64, u64)> {
    let (unit, bounds) = value.trim().split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = bounds.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let number = |n: &str| {
        n.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| n.parse::<u64>().ok())
            .flatten()
    };
    let (a, b, total) = (number(a)?, number(b)?, number(total)?);
    (a <= b && b < total).then_some((a, b, total))
}

#[cfg(test)]
fn content_range_total(value: &str) -> Option<u64> {
    content_range(value).map(|(_, _, total)| total)
}

// Keep a single source's normal three-segment fanout, while bounding
// additional range workers across fetchers. Segment lanes never wait for one.
const HOST_RANGE_WORKERS: usize = 96;
const SOURCE_RANGE_WORKERS: usize = IN_FLIGHT * RANGE_PARTS_USIZE;
static HOST_RANGES: AtomicUsize = AtomicUsize::new(0);
const HOST_ASSEMBLY_BYTES: usize = 512 * 1024 * 1024;
const SOURCE_ASSEMBLY_BYTES: usize = IN_FLIGHT * 64 * 1024 * 1024;
static HOST_ASSEMBLY: AtomicUsize = AtomicUsize::new(0);
struct RangePermit<'a> {
    host: &'a AtomicUsize,
    source: &'a AtomicUsize,
    amount: usize,
}
impl<'a> RangePermit<'a> {
    fn acquire(
        host: &'a AtomicUsize,
        host_limit: usize,
        source: &'a AtomicUsize,
        source_limit: usize,
        amount: usize,
    ) -> Option<Self> {
        #[allow(deprecated)] // try_update postdates the 1.85 MSRV.
        let take = |counter: &AtomicUsize, limit| {
            counter
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    n.checked_add(amount).filter(|&sum| sum <= limit)
                })
                .is_ok()
        };
        if !take(source, source_limit) {
            return None;
        }
        if !take(host, host_limit) {
            source.fetch_sub(amount, Ordering::Relaxed);
            return None;
        }
        Some(Self {
            host,
            source,
            amount,
        })
    }
}
impl Drop for RangePermit<'_> {
    fn drop(&mut self) {
        self.host.fetch_sub(self.amount, Ordering::Relaxed);
        self.source.fetch_sub(self.amount, Ordering::Relaxed);
    }
}

/// Per-source politeness toward the origin. A 429 or 503 pauses every request
/// for this source (honouring `Retry-After`) and halves its parallelism; clean
/// segments restore it slowly. Kept across reconnects, so a reconnect does not
/// reset a rate limit.
#[derive(Debug, Default)]
pub struct Throttle {
    /// Halvings of [`RANGE_PARTS`] in force: 0 → 6 parts, 1 → 3, 2 → one whole GET.
    level: AtomicU64,
    clean: AtomicU64,
    until: Mutex<Option<Instant>>,
    /// 429/503 responses seen.
    pub limited: AtomicU64,
    active_ranges: AtomicUsize,
    assembly_bytes: AtomicUsize,
    /// Ranged segments delayed by process or source assembly pressure.
    pub assembly_pressure: AtomicU64,
    /// Parts run on the segment lane due to local admission or spawn pressure.
    pub range_inline: AtomicU64,
}

impl Throttle {
    /// Parallel ranges per segment right now.
    fn parts(&self) -> u64 {
        match self.level.load(Ordering::Relaxed) {
            0 => RANGE_PARTS,
            1 => RANGE_PARTS / 2,
            _ => 1,
        }
    }

    /// Segments in flight right now.
    fn in_flight(&self) -> usize {
        match self.level.load(Ordering::Relaxed) {
            0 => IN_FLIGHT,
            1 => 2,
            _ => 1,
        }
    }

    /// The origin told us to slow down.
    fn penalize(&self, retry_after: Option<Duration>) {
        self.limited.fetch_add(1, Ordering::Relaxed);
        self.clean.store(0, Ordering::Relaxed);
        let pause = retry_after.unwrap_or(THROTTLE_DEFAULT).min(THROTTLE_MAX);
        let mut until = self.until.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        // Concurrent 429s from one burst are one event: halve only once per pause.
        if until.is_none_or(|u| u <= now) {
            let level = self.level.load(Ordering::Relaxed);
            self.level.store((level + 1).min(2), Ordering::Relaxed);
        }
        let end = now + pause;
        *until = Some(until.map_or(end, |u| u.max(end)));
    }

    /// A segment finished cleanly.
    fn segment_ok(&self) {
        if self.clean.fetch_add(1, Ordering::Relaxed) + 1 >= CLEAN_TO_RECOVER {
            self.clean.store(0, Ordering::Relaxed);
            let level = self.level.load(Ordering::Relaxed);
            self.level.store(level.saturating_sub(1), Ordering::Relaxed);
        }
    }

    /// How long requests must still wait.
    fn remaining(&self) -> Duration {
        self.until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or(Duration::ZERO, |u| {
                u.saturating_duration_since(Instant::now())
            })
    }
}

/// Parse a `Retry-After` in seconds (the HTTP-date form falls back to the default).
fn retry_after(value: &str) -> Option<Duration> {
    value.trim().parse().ok().map(Duration::from_secs)
}

/// A failed attempt, and whether trying again can help.
#[derive(Debug)]
struct Failure {
    message: String,
    fatal: bool,
}

impl Failure {
    fn retry(message: String) -> Self {
        Self {
            message,
            fatal: false,
        }
    }

    /// From a status. Other 4xx (403, 410, ...) are final: repeating them only
    /// looks like abuse. 404 is retried: a new segment can lag its playlist.
    fn status(what: &str, status: u16) -> Self {
        Self {
            message: format!("{what}: http {status}"),
            fatal: (400..500).contains(&status) && !matches!(status, 404 | 408 | 429),
        }
    }
}

/// Live fetch statistics for one source (lock-free; read by reporting).
#[derive(Debug, Default)]
pub struct FetchStats {
    /// Coordinator dispatch polls delayed by local download admission.
    pub admission_delays: AtomicU64,
    /// Completed segments refused by retained capacity admission.
    pub window_refusals: AtomicU64,
    active_downloads: AtomicUsize,
    /// Segments fetched and published.
    pub segments_fetched: AtomicU64,
    /// Segments given up on (expired or failing past their deadline).
    pub segments_skipped: AtomicU64,
    /// Bytes downloaded.
    pub bytes: AtomicU64,
    /// Last segment's fetch rate: media seconds per wall second, x1000.
    pub last_rate_milli: AtomicU64,
    /// Smoothed fetch rate (EWMA, alpha 1/4), x1000.
    pub avg_rate_milli: AtomicU64,
    /// 1 when the last transfer used ranges, else 0. A whole GET does not
    /// test whether the origin supports ranges.
    pub ranges_supported: AtomicU64,
    /// Set when a fetcher gave up on the origin: the next connect lets libav
    /// open it directly (then the flag clears), so a fetcher-specific failure
    /// cannot keep a source down.
    pub bypass_next: AtomicBool,
    /// Politeness state toward this origin.
    pub throttle: Throttle,
}

impl FetchStats {
    fn record(&self, bytes: usize, media: f64, wall: Duration, ranged: bool) {
        self.segments_fetched.fetch_add(1, Ordering::Relaxed);
        self.bytes
            .fetch_add(u64::try_from(bytes).unwrap_or(0), Ordering::Relaxed);
        self.ranges_supported
            .store(u64::from(ranged), Ordering::Relaxed);
        let rate = if wall.is_zero() {
            0
        } else {
            // Float only for a human-facing statistic, never for timing.
            let micros = wall.as_micros().max(1);
            let media_micros = Duration::from_secs_f64(media.clamp(0.0, 1e6)).as_micros();
            u64::try_from(media_micros.saturating_mul(1000) / micros).unwrap_or(u64::MAX)
        };
        self.last_rate_milli.store(rate, Ordering::Relaxed);
        let prev = self.avg_rate_milli.load(Ordering::Relaxed);
        let avg = if prev == 0 {
            rate
        } else {
            (prev * 3 + rate) / 4
        };
        self.avg_rate_milli.store(avg, Ordering::Relaxed);
    }
}

// Control-plane/coordinator only: never acquired by the output path.
type ObservationGate = Mutex<Option<crate::hls_event_observer::HlsEventObserver>>;

fn retire_observer(gate: Option<Arc<ObservationGate>>) {
    if let Some(gate) = gate {
        if let Some(mut observer) = gate.lock().unwrap_or_else(PoisonError::into_inner).take() {
            observer.retire();
        }
    }
}

#[derive(Default)]
struct FetchRegistration {
    generation: u64,
    url: Option<String>,
    observation_active: Option<std::sync::Weak<ObservationGate>>,
    /// Kept across generations so throttle and bypass state outlive a
    /// reconnect, and dropped with the registration when the source is removed.
    stats: Option<Arc<FetchStats>>,
}

fn urls() -> &'static Mutex<HashMap<String, FetchRegistration>> {
    static URLS: OnceLock<Mutex<HashMap<String, FetchRegistration>>> = OnceLock::new();
    URLS.get_or_init(Default::default)
}

/// Invalidate the old fetcher before the replacement audio or video starts.
/// `generation` is the caller's lifecycle token, which fetchers present later,
/// so it survives [`forget_source`] without a parallel counter to keep in step.
/// URL publication uses the registry lock. Observation invalidation completes
/// before this returns: it waits for the old off-clock batch, then retires its
/// sink outside URL/window locks. It is not an output-path operation.
pub(crate) fn begin_generation_at(id: &str, generation: u64) {
    let mut map = urls().lock().unwrap_or_else(PoisonError::into_inner);
    let entry = map.entry(id.to_owned()).or_default();
    let old = entry.observation_active.take().and_then(|w| w.upgrade());
    entry.generation = generation;
    entry.url = None;
    drop(map);
    // Completion fence: wait for an in-flight batch, then invalidate its sink.
    // Never invoke a sink callback while holding the URL/window locks.
    retire_observer(old);
}

/// Registered fetch ids starting with `prefix` (registry-leak tests).
#[cfg(test)]
pub(crate) fn retained_ids(prefix: &str) -> usize {
    urls()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .keys()
        .filter(|id| id.starts_with(prefix))
        .count()
}

/// Next-generation shorthand for tests that do not own a lifecycle token.
#[cfg(test)]
fn begin_generation(id: &str) -> u64 {
    let next = urls()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(id)
        .map_or(1, |entry| entry.generation.saturating_add(1));
    begin_generation_at(id, next);
    next
}

/// Drop a removed source's registration and stats, so retained entries track
/// the live source count rather than every id the process has ever seen.
/// Only the named generation is dropped, so a newer lifecycle keeps its entry.
/// An absent entry fences stale workers exactly as a newer generation does:
/// every lookup below refuses it, and none of them recreates it.
pub(crate) fn forget_source(id: &str, generation: u64) {
    let mut map = urls().lock().unwrap_or_else(PoisonError::into_inner);
    if map
        .get(id)
        .is_some_and(|entry| entry.generation == generation)
    {
        map.remove(id);
    }
}

/// This lifecycle's [`FetchStats`], or `None` once it no longer owns the id.
fn stats_for(id: &str, generation: u64) -> Option<Arc<FetchStats>> {
    urls()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(id)
        .filter(|entry| entry.generation == generation)
        .map(|entry| Arc::clone(entry.stats.get_or_insert_with(Default::default)))
}

/// Install the local fetch only while its lifecycle still owns this id.
fn publish_url(id: &str, generation: u64, local_url: &str) -> Result<(), String> {
    let mut map = urls().lock().unwrap_or_else(PoisonError::into_inner);
    let entry = map
        .get_mut(id)
        .filter(|entry| entry.generation == generation)
        .ok_or("source replaced before fetch publication")?;
    entry.url = Some(local_url.to_owned());
    Ok(())
}

/// Return only the fetched copy belonging to this exact source lifecycle.
#[must_use]
pub fn shared_url(id: &str, generation: u64) -> Option<String> {
    urls()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(id)
        .filter(|entry| entry.generation == generation)
        .and_then(|entry| entry.url.clone())
}

/// A slot reserves one full `MAX_SEGMENT_BYTES` payload before the GET.
/// It follows successful bytes through the completion channel and reorder map.
#[derive(Debug)]
struct DownloadSlot<'a> {
    host: &'a AtomicUsize,
    stats: Arc<FetchStats>,
}
impl<'a> DownloadSlot<'a> {
    fn acquire(host: &'a AtomicUsize, stats: &Arc<FetchStats>) -> Option<Self> {
        if stats.active_downloads.fetch_add(1, Ordering::Relaxed) >= IN_FLIGHT {
            stats.active_downloads.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        let slot = Self {
            host,
            stats: Arc::clone(stats),
        };
        (host.fetch_add(1, Ordering::Relaxed) < PROCESS_DOWNLOADS).then_some(slot)
    }
}
impl Drop for DownloadSlot<'_> {
    fn drop(&mut self) {
        self.host.fetch_sub(1, Ordering::Relaxed);
        self.stats.active_downloads.fetch_sub(1, Ordering::Relaxed);
    }
}

struct WindowBudget {
    host: Arc<AtomicUsize>,
    limit: usize,
    held: usize,
}
impl Default for WindowBudget {
    fn default() -> Self {
        static HOST: OnceLock<Arc<AtomicUsize>> = OnceLock::new();
        Self {
            host: Arc::clone(HOST.get_or_init(Arc::default)),
            limit: PROCESS_WINDOW_BYTES,
            held: 0,
        }
    }
}
impl WindowBudget {
    /// Under the window lock. Never release an old entry to make room for a
    /// replacement that may subsequently fail to acquire the difference.
    fn replace(&mut self, old: usize, new: usize) -> bool {
        if u64::try_from(new).unwrap_or(u64::MAX) > MAX_SEGMENT_BYTES {
            return false;
        }
        if new > old {
            #[allow(deprecated)] // try_update postdates the 1.85 MSRV.
            let reserved = self
                .host
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(new - old).filter(|&sum| sum <= self.limit)
                });
            if reserved.is_err() {
                return false;
            }
        } else {
            self.host.fetch_sub(old - new, Ordering::Relaxed);
        }
        self.held = self.held - old + new;
        true
    }
}
impl Drop for WindowBudget {
    fn drop(&mut self) {
        self.host.fetch_sub(self.held, Ordering::Relaxed);
    }
}

/// A completed segment in the local window.
struct LocalSegment {
    local_seq: u64,
    duration: f64,
    discontinuity: bool,
    bytes: Arc<Vec<u8>>,
}

/// State shared by the coordinator and the loopback server.
struct Shared {
    prefix: String,
    reader_bytes: AtomicUsize,
    window: Mutex<Window>,
    ready: Condvar,
    stop: AtomicBool,
    reload_stop: Arc<AtomicBool>,
}

struct Window {
    target_duration: f64,
    segments: VecDeque<LocalSegment>,
    budget: WindowBudget,
    next_local: u64,
    /// The coordinator gave up (unsupported playlist after start, etc.).
    failed: Option<String>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Window> {
        self.window.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish(&self, duration: f64, discontinuity: bool, bytes: Vec<u8>) -> bool {
        let mut w = self.lock();
        let old = if w.segments.len() == WINDOW {
            w.segments.front().map_or(0, |s| s.bytes.capacity())
        } else {
            0
        };
        if !w.budget.replace(old, bytes.capacity()) {
            return false;
        }
        let local_seq = w.next_local;
        w.next_local += 1;
        w.segments.push_back(LocalSegment {
            local_seq,
            duration,
            discontinuity,
            bytes: Arc::new(bytes),
        });
        while w.segments.len() > WINDOW {
            w.segments.pop_front();
        }
        drop(w);
        self.ready.notify_all();
        true
    }

    /// The local playlist, or `None` once the origin is given up on.
    fn playlist(&self) -> Option<String> {
        let w = self.lock();
        if w.failed.is_some() {
            return None;
        }
        let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
        let target = w.target_duration.ceil().max(1.0);
        let _ = writeln!(out, "#EXT-X-TARGETDURATION:{target}");
        let first = w.segments.front().map_or(w.next_local, |s| s.local_seq);
        let _ = writeln!(out, "#EXT-X-MEDIA-SEQUENCE:{first}");
        for s in &w.segments {
            if s.discontinuity {
                out.push_str("#EXT-X-DISCONTINUITY\n");
            }
            let _ = write!(
                out,
                "#EXTINF:{:.6},\n{}/s/{}.ts\n",
                s.duration, self.prefix, s.local_seq
            );
        }
        Some(out)
    }

    /// Give up on the origin (see [`DEAD_ORIGIN`]).
    fn fail(&self, reason: String) {
        self.reload_stop.store(true, Ordering::Release);
        self.lock().failed = Some(reason);
        self.ready.notify_all();
    }

    /// Admit while still holding the window reference. The socket writer
    /// takes only this lease, never the window lock, across the response.
    fn lease(&self, local_seq: u64) -> Result<Option<ReaderLease<'_>>, ()> {
        let w = self.lock();
        let Some(segment) = w.segments.iter().find(|s| s.local_seq == local_seq) else {
            return Ok(None);
        };
        let permit = RangePermit::acquire(
            &ACTIVE_READER_BYTES,
            PROCESS_READER_BYTES,
            &self.reader_bytes,
            READER_BYTES,
            segment.bytes.capacity(),
        )
        .ok_or(())?;
        Ok(Some(ReaderLease {
            bytes: Arc::clone(&segment.bytes),
            _permit: permit,
        }))
    }

    #[cfg(test)]
    fn segment(&self, local_seq: u64) -> Option<Arc<Vec<u8>>> {
        self.lock()
            .segments
            .iter()
            .find(|s| s.local_seq == local_seq)
            .map(|s| Arc::clone(&s.bytes))
    }
}

struct ReaderLease<'a> {
    bytes: Arc<Vec<u8>>,
    _permit: RangePermit<'a>,
}

/// A running fetcher for one live media playlist. Dropping it stops the
/// coordinator and the loopback server.
pub(crate) struct HlsFetcher {
    shared: Arc<Shared>,
    source_id: String,
    local_url: String,
    generation: u64,
    observation_gate: Arc<ObservationGate>,
}

impl Drop for HlsFetcher {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.reload_stop.store(true, Ordering::Release);
        self.shared.ready.notify_all();
        // Only our own entry: a replacement may already have registered.
        let mut map = urls().lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(&self.source_id) {
            if entry.generation == self.generation && entry.url.as_ref() == Some(&self.local_url) {
                entry.url = None;
            }
        }
        drop(map);
        // Owned by the ingest supervisor, never the output clock. Complete the
        // in-flight evidence batch and retire its sink before teardown returns.
        retire_observer(Some(Arc::clone(&self.observation_gate)));
    }
}

impl HlsFetcher {
    /// Snapshot once on the ingest worker, never in the output loop.
    pub(crate) fn playout_duration(&self) -> Option<Duration> {
        Duration::try_from_secs_f64(self.shared.lock().target_duration).ok()
    }

    /// Whether the origin was given up on. Such a fetcher serves nothing more.
    pub(crate) fn has_failed(&self) -> bool {
        self.shared.lock().failed.is_some()
    }

    /// Give a kept fetcher the observer of a new connection. The old one is
    /// retired, so no observation reaches a connection that has ended.
    ///
    /// # Errors
    /// The source was replaced: its successor has an observer of its own.
    pub(crate) fn observe(
        &self,
        observer: crate::hls_event_observer::HlsEventObserver,
    ) -> Result<(), String> {
        let map = urls().lock().unwrap_or_else(PoisonError::into_inner);
        if map
            .get(&self.source_id)
            .is_none_or(|entry| entry.generation != self.generation)
        {
            return Err("source replaced before observer attachment".to_owned());
        }
        let old = self
            .observation_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(observer);
        drop(map);
        if let Some(mut old) = old {
            old.retire();
        }
        Ok(())
    }

    /// Start fetching `playlist_url` (a live MEDIA playlist) and wait until its
    /// first segment is in memory. Returns `Err` when the playlist cannot be
    /// handled this way (the caller opens the origin with libav instead), when
    /// nothing arrives in time, or when `stop` is raised.
    pub(crate) fn start(
        source_id: &str,
        playlist_url: &str,
        headers: &RequestHeaders,
        stop: &AtomicBool,
        generation: u64,
    ) -> Result<Self, String> {
        Self::start_with_observer(source_id, playlist_url, headers, stop, generation, None)
    }

    /// Inject a bounded observer owned solely by this fetch coordinator.
    /// The caller must replace service registration before beginning a new fetch generation.
    pub(crate) fn start_with_observer(
        source_id: &str,
        playlist_url: &str,
        headers: &RequestHeaders,
        stop: &AtomicBool,
        generation: u64,
        observer: Option<crate::hls_event_observer::HlsEventObserver>,
    ) -> Result<Self, String> {
        let has_observer = observer.is_some();
        let observation_active = Arc::new(Mutex::new(observer));
        if has_observer {
            let mut map = urls().lock().unwrap_or_else(PoisonError::into_inner);
            let entry = map
                .get_mut(source_id)
                .filter(|e| e.generation == generation)
                .ok_or("source replaced before observer attachment")?;
            let old = entry
                .observation_active
                .replace(Arc::downgrade(&observation_active))
                .and_then(|w| w.upgrade());
            drop(map);
            retire_observer(old);
        }
        let st = stats_for(source_id, generation).ok_or("source replaced before fetch start")?;
        // A family-pinned source never bypasses: libav cannot hold the pin
        // across its own segment requests (issue #498), so its direct open
        // would only fetch from the refused family.
        if st.bypass_next.swap(false, Ordering::AcqRel) && headers.ip == IpPin::Any {
            return Err("bypassed after the fetcher gave up on this origin".to_owned());
        }
        Self::launch(
            source_id,
            playlist_url,
            headers,
            stop,
            Some((generation, st)),
            has_observer,
            observation_active,
        )
    }

    /// A fetcher no other rail shares: it registers no URL and keeps its own
    /// statistics. For the audio rail of a family-pinned `YouTube` source that
    /// has no video fetcher to share (issue #498): libav would fetch its
    /// segments over the system's default family.
    pub(crate) fn start_private(
        source_id: &str,
        playlist_url: &str,
        headers: &RequestHeaders,
        stop: &AtomicBool,
    ) -> Result<Self, String> {
        Self::launch(
            source_id,
            playlist_url,
            headers,
            stop,
            None,
            false,
            Arc::new(Mutex::new(None)),
        )
    }

    /// Probe, spawn and wait for the first segment. `registered` is the
    /// lifecycle generation and its shared statistics; `None` runs a private
    /// fetcher (fresh statistics, no URL publication).
    fn launch(
        source_id: &str,
        playlist_url: &str,
        headers: &RequestHeaders,
        stop: &AtomicBool,
        registered: Option<(u64, Arc<FetchStats>)>,
        has_observer: bool,
        observation_active: Arc<ObservationGate>,
    ) -> Result<Self, String> {
        let (generation, st) = match registered {
            Some((generation, st)) => (Some(generation), st),
            None => (None, Arc::new(FetchStats::default())),
        };
        let base = url::Url::parse(playlist_url).map_err(|e| format!("playlist url: {e}"))?;
        let agent = agent_with(headers);
        // Probe the playlist once synchronously so an unsupported one falls back
        // before any thread starts.
        // On a helper thread, so a stop does not wait for an origin that never
        // answers.
        let probe = (agent.clone(), base.clone(), Arc::clone(&st));
        let (first, _) = crate::audio::run_until_stop(stop, move || {
            let (agent, base, st) = probe;
            fetch_playlist(&agent, base.as_str(), &st.throttle)
        })
        .ok_or("the playlist request was abandoned")??;
        // A playlist can switch to encrypted media on any reload. Require a
        // fresh unguessable path for both the manifest and its clear segments.
        let mut nonce = [0u8; 16];
        aws_lc_rs::rand::fill(&mut nonce).map_err(|_| "loopback path unavailable")?;
        let shared = Arc::new(Shared {
            prefix: format!("/{:032x}", u128::from_be_bytes(nonce)),
            reader_bytes: AtomicUsize::new(0),
            window: Mutex::new(Window {
                target_duration: first.target_duration,
                segments: VecDeque::new(),
                budget: WindowBudget::default(),
                next_local: 0,
                failed: None,
            }),
            ready: Condvar::new(),
            stop: AtomicBool::new(false),
            reload_stop: Arc::default(),
        });
        let listener = TcpListener::bind("[::1]:0").map_err(|e| format!("loopback bind: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let local_url = format!("http://[::1]:{port}{}/live.m3u8", shared.prefix);
        spawn_server(source_id, listener, Arc::clone(&shared))?;
        let coord_shared = Arc::clone(&shared);
        let id = source_id.to_owned();
        let observation_gate = Arc::clone(&observation_active);
        let segment_mode = SegmentMode::for_source(
            source_id,
            &std::env::var(WHOLE_SEGMENT_SOURCES_ENV).unwrap_or_default(),
        );
        if segment_mode == SegmentMode::Whole {
            tracing::info!(source = source_id, "hls fetch: using whole segment GETs");
        }
        std::thread::Builder::new()
            .name(format!("multiview-hls-{source_id}"))
            .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
                let origin = Origin {
                    id: &id,
                    agent: &agent,
                    playlist: &base,
                    segment_mode,
                    journal: has_observer.then(crate::event_journal::feed).flatten(),
                };
                coordinate(
                    &origin,
                    first,
                    &coord_shared,
                    &st,
                    &observation_active,
                    DEAD_ORIGIN,
                );
            })
            .map_err(|e| {
                // No fetcher guard exists yet to stop the listener on failure.
                shared.stop.store(true, Ordering::Release);
                format!("spawn hls coordinator: {e}")
            })?;
        let fetcher = Self {
            shared,
            source_id: source_id.to_owned(),
            local_url,
            generation: generation.unwrap_or(0),
            observation_gate,
        };
        // Wait for the first segment (stop-responsive).
        let deadline = Instant::now() + FIRST_SEGMENT_DEADLINE;
        let mut w = fetcher.shared.lock();
        loop {
            if !w.segments.is_empty() {
                break;
            }
            if let Some(err) = w.failed.clone() {
                return Err(err);
            }
            let now = Instant::now();
            if stop.load(Ordering::Acquire) || now >= deadline {
                return Err("no live segment arrived".to_owned());
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            w = fetcher
                .shared
                .ready
                .wait_timeout(w, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(w);
        if let Some(generation) = generation {
            publish_url(source_id, generation, &fetcher.local_url)?;
        }
        Ok(fetcher)
    }

    /// The loopback playlist URL libav should open.
    pub(crate) fn local_url(&self) -> &str {
        &self.local_url
    }
}

/// The address family every origin request of a source is pinned to (issue
/// #498). A `YouTube` master is signed for the client address that resolved it
/// (`/ip/<addr>/`), and googlevideo answers 403 to a segment fetched from the
/// other family, so such a source's playlist and segment requests connect only
/// to that family's addresses of the origin host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IpPin {
    /// No pin: every resolved address, system order.
    #[default]
    Any,
    /// IPv4 addresses only.
    V4,
    /// IPv6 addresses only.
    V6,
}

impl IpPin {
    /// The pin for a `YouTube` master's media family (issue #498).
    #[cfg(feature = "youtube")]
    #[must_use]
    pub fn from_media(family: multiview_input::youtube::MediaFamily) -> Self {
        match family {
            multiview_input::youtube::MediaFamily::V4 => Self::V4,
            multiview_input::youtube::MediaFamily::V6 => Self::V6,
            _ => Self::Any,
        }
    }

    /// The operator-facing name (`IPv4` / `IPv6` / `any`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::V4 => "IPv4",
            Self::V6 => "IPv6",
        }
    }

    fn ureq(self) -> ureq::config::IpFamily {
        match self {
            Self::Any => ureq::config::IpFamily::Any,
            Self::V4 => ureq::config::IpFamily::Ipv4Only,
            Self::V6 => ureq::config::IpFamily::Ipv6Only,
        }
    }
}

/// Operator-set request headers (`user_agent` / `referrer`) for one source,
/// and the source's address-family pin.
///
/// Only these two headers are ever sent; values containing CR, LF or any other
/// control character are dropped (header-injection guard, mirroring the config
/// validator). There is no origin policy: as with libav before the fetcher
/// existed, the headers go on every request of the source (playlist, segments,
/// redirect hops and segment hosts). The [`IpPin`] applies to every one of
/// those connections too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RequestHeaders {
    user_agent: Option<String>,
    referer: Option<String>,
    ip: IpPin,
}

impl RequestHeaders {
    pub(crate) fn new(user_agent: Option<&str>, referer: Option<&str>) -> Self {
        let clean = |v: Option<&str>| {
            v.filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
                .map(str::to_owned)
        };
        Self {
            user_agent: clean(user_agent),
            referer: clean(referer),
            ip: IpPin::Any,
        }
    }

    /// The same headers with every connection pinned to `ip`.
    #[must_use]
    pub(crate) fn with_ip(mut self, ip: IpPin) -> Self {
        self.ip = ip;
        self
    }
}

#[cfg(test)]
fn agent() -> ureq::Agent {
    agent_with(&RequestHeaders::default())
}

fn agent_with(headers: &RequestHeaders) -> ureq::Agent {
    let mut builder = ureq::Agent::config_builder();
    if let Some(ua) = &headers.user_agent {
        builder = builder.user_agent(ua.as_str());
    }
    if let Some(referer) = headers.referer.clone() {
        builder = builder.middleware(
            move |mut req: ureq::http::Request<ureq::SendBody<'_>>,
                  next: ureq::middleware::MiddlewareNext<'_>|
                  -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
                if let Ok(v) = ureq::http::HeaderValue::from_str(&referer) {
                    req.headers_mut().insert(ureq::http::header::REFERER, v);
                }
                next.handle(req)
            },
        );
    }
    let config = builder
        .http_status_as_error(false)
        .ip_family(headers.ip.ureq())
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(CALL_TIMEOUT))
        .max_idle_connections_per_host(RANGE_PARTS_USIZE * IN_FLIGHT + 2)
        .build();
    ureq::Agent::new_with_config(config)
}

const RANGE_PARTS_USIZE: usize = 6;

/// Fetch and parse the playlist; returns it with its final URL (after redirects).
fn fetch_playlist(
    agent: &ureq::Agent,
    url: &str,
    throttle: &Throttle,
) -> Result<(OriginPlaylist, String), String> {
    fetch_playlist_until_stop(agent, url, throttle, &AtomicBool::new(false))
}

fn fetch_playlist_until_stop(
    agent: &ureq::Agent,
    url: &str,
    throttle: &Throttle,
    stop: &AtomicBool,
) -> Result<(OriginPlaylist, String), String> {
    use ureq::ResponseExt as _;
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(300));
        }
        if stop.load(Ordering::Acquire) {
            return Err("playlist stopped".to_owned());
        }
        // Never queue behind a rate limit here: the caller reloads later.
        if !throttle.remaining().is_zero() {
            return Err("rate limited".to_owned());
        }
        let response = agent.get(url).call();
        if stop.load(Ordering::Acquire) {
            return Err("playlist stopped".to_owned());
        }
        match response {
            Ok(resp) if resp.status().as_u16() == 200 => {
                let final_url = resp.get_uri().to_string();
                let body = resp
                    .into_body()
                    .with_config()
                    .limit(4 * 1024 * 1024)
                    .read_to_string()
                    .map_err(|e| e.to_string())?;
                let base = url::Url::parse(&final_url).map_err(|_| "invalid playlist base")?;
                let parsed = parse_at(&body, Some(&base))
                    .map_err(|u| format!("unsupported playlist: {u:?}"))?;
                return Ok((parsed, final_url));
            }
            Ok(resp) => {
                let status = resp.status().as_u16();
                if matches!(status, 429 | 503) {
                    throttle.penalize(header_retry_after(&resp));
                }
                let failure = Failure::status("playlist", status);
                if failure.fatal || status == 429 {
                    return Err(failure.message);
                }
                last = failure.message;
            }
            Err(_) => "playlist transport failed".clone_into(&mut last),
        }
    }
    Err(last)
}

/// Fetch a small text resource (an HLS master playlist) carrying `headers`;
/// returns the body with its effective (post-redirect) URL. Control/IO plane.
pub(crate) fn fetch_text(
    headers: &RequestHeaders,
    url: &str,
    max_bytes: u64,
) -> Result<(String, String), String> {
    use ureq::ResponseExt as _;
    let resp = agent_with(headers)
        .get(url)
        .call()
        .map_err(|e| e.to_string())?;
    if resp.status().as_u16() != 200 {
        return Err(format!("status {}", resp.status().as_u16()));
    }
    let final_url = resp.get_uri().to_string();
    let body = resp
        .into_body()
        .with_config()
        .limit(max_bytes)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    Ok((final_url, body))
}

fn header_retry_after(resp: &ureq::http::Response<ureq::Body>) -> Option<Duration> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(retry_after)
}

/// Do not buffer error bodies (or a whole object returned for a continuation).
fn segment_response(
    agent: &ureq::Agent,
    url: &str,
    range: Option<(u64, u64)>,
    throttle: &Throttle,
) -> Result<ureq::http::Response<ureq::Body>, Failure> {
    let mut req = agent.get(url).header("Accept-Encoding", "identity");
    if let Some((a, b)) = range {
        req = req.header("Range", &format!("bytes={a}-{b}"));
    }
    let resp = req
        .call()
        .map_err(|_| Failure::retry("segment transport failed".to_owned()))?;
    if matches!(resp.status().as_u16(), 429 | 503) {
        throttle.penalize(header_retry_after(&resp));
    }
    Ok(resp)
}

fn interval(response: &ureq::http::Response<ureq::Body>) -> Result<(u64, u64, u64), Failure> {
    let mut headers = response.headers().get_all("content-range").iter();
    let parsed = headers
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(content_range);
    parsed
        .filter(|_| headers.next().is_none())
        .ok_or_else(|| Failure::retry("invalid segment Content-Range".to_owned()))
}

fn read_part(mut input: impl std::io::Read, dst: &mut [u8]) -> Result<(), Failure> {
    if input.read_exact(dst).is_err() || !matches!(input.read(&mut [0]), Ok(0)) {
        return Err(Failure::retry("range body length mismatch".to_owned()));
    }
    Ok(())
}

/// Loopback client for server tests, including non-success status assertions.
#[cfg(test)]
fn get(
    agent: &ureq::Agent,
    url: &str,
    range: Option<(u64, u64)>,
    throttle: &Throttle,
) -> Result<(u16, Option<u64>, Vec<u8>), String> {
    let response = segment_response(agent, url, range, throttle).map_err(|e| e.message)?;
    let status = response.status().as_u16();
    let total = response
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(content_range_total);
    let body = response
        .into_body()
        .with_config()
        .limit(MAX_SEGMENT_BYTES)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    Ok((status, total, body))
}

/// Retry `f` up to `attempts` times while `deadline` allows, waiting out any
/// rate-limit pause first. A fatal failure stops at once.
fn with_retries<T>(
    attempts: u32,
    deadline: Instant,
    stop: &AtomicBool,
    throttle: &Throttle,
    mut f: impl FnMut() -> Result<T, Failure>,
) -> Result<T, String> {
    let mut last = String::from("no attempt");
    for attempt in 0..attempts {
        if attempt > 0 {
            let ms = (250 * u64::from(attempt.min(4))).min(RETRY_PAUSE_MAX_MS);
            std::thread::sleep(Duration::from_millis(ms));
        }
        loop {
            let pause = throttle.remaining();
            if pause.is_zero() || stop.load(Ordering::Acquire) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(pause.min(Duration::from_millis(100)));
        }
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            break;
        }
        match f() {
            Ok(v) => return Ok(v),
            Err(e) if e.fatal => return Err(e.message),
            Err(e) => last = e.message,
        }
    }
    Err(last)
}

/// Unknown-length and range-refusing origins must not cause a final doubling
/// just to discover EOF at the segment ceiling. Grow only on actual input.
fn read_whole(mut input: impl std::io::Read, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        let want = chunk.len().min(limit - body.len() + 1);
        let buf = chunk
            .get_mut(..want)
            .ok_or_else(|| Failure::retry("invalid read size".to_owned()))?;
        let n = input
            .read(buf)
            .map_err(|_| Failure::retry("segment read failed".to_owned()))?;
        if n == 0 {
            return Ok(body);
        }
        if n > limit - body.len() {
            return Err(Failure {
                fatal: true,
                message: "segment too large".to_owned(),
            });
        }
        if body.capacity() - body.len() < n {
            let target = (body.capacity() * 2).max(body.len() + n).min(limit);
            body.try_reserve_exact(target - body.len())
                .map_err(|_| Failure {
                    fatal: true,
                    message: "segment allocation refused".to_owned(),
                })?;
        }
        body.extend_from_slice(
            buf.get(..n)
                .ok_or_else(|| Failure::retry("invalid read length".to_owned()))?,
        );
    }
}

/// Fetch one segment: use a whole GET in whole mode or when throttled to one
/// part. Otherwise probe for range support and fetch the rest in parallel.
/// Returns `(bytes, ranged)`, where `ranged` describes the transfer, not the origin.
fn fetch_segment(
    agent: &ureq::Agent,
    url: &str,
    deadline: Instant,
    stop: &AtomicBool,
    throttle: &Throttle,
    mode: SegmentMode,
) -> Result<(Vec<u8>, bool), String> {
    const ZEROS: &[u8] = &[0; 64 * 1024];
    let probe =
        (mode != SegmentMode::Whole && throttle.parts() != 1).then_some((0, PROBE_BYTES - 1));
    // A newly listed segment can briefly 404. Keep retrying to the deadline.
    let (mut out, total) = with_retries(u32::MAX, deadline, stop, throttle, || {
        let response = segment_response(agent, url, probe, throttle)?;
        match response.status().as_u16() {
            200 => {
                let mut response = response.into_body();
                let body = if let Some(len) = response.content_length() {
                    if len > MAX_SEGMENT_BYTES {
                        return Err(Failure {
                            fatal: true,
                            message: "segment too large".to_owned(),
                        });
                    }
                    let mut dst = vec![0; usize::try_from(len).unwrap_or_default()];
                    read_part(response.as_reader(), &mut dst)?;
                    dst
                } else {
                    read_whole(
                        response.into_reader(),
                        usize::try_from(MAX_SEGMENT_BYTES).unwrap_or_default(),
                    )?
                };
                Ok((body, None))
            }
            206 if probe.is_some() => {
                // Invalid probe metadata is not a lagging segment. Do not
                // retry it for the entire first-segment deadline.
                let (a, b, total) = interval(&response).map_err(|mut err| {
                    err.fatal = true;
                    err
                })?;
                if a != 0 || b >= PROBE_BYTES || total > MAX_SEGMENT_BYTES {
                    return Err(Failure {
                        fatal: true,
                        message: "invalid or oversized segment probe".to_owned(),
                    });
                }
                let mut prefix = vec![0; usize::try_from(b + 1).unwrap_or_default()];
                read_part(response.into_body().into_reader(), &mut prefix)?;
                Ok((prefix, Some(total)))
            }
            status => Err(Failure::status("segment", status)),
        }
    })?;
    let Some(total) = total else {
        return Ok((out, false));
    };
    let have = out.len();
    let len = usize::try_from(total).map_err(|_| "segment size overflow")?;
    if have == len {
        return Ok((out, true));
    }
    // Charge only active assembly, not the later coordinator/window ownership.
    let mut delayed = false;
    let _bytes = loop {
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err("range assembly admission stopped or expired".to_owned());
        }
        if let Some(permit) = RangePermit::acquire(
            &HOST_ASSEMBLY,
            HOST_ASSEMBLY_BYTES,
            &throttle.assembly_bytes,
            SOURCE_ASSEMBLY_BYTES,
            len,
        ) {
            break permit;
        }
        if !delayed {
            throttle.assembly_pressure.fetch_add(1, Ordering::Relaxed);
            delayed = true;
        }
        std::thread::sleep(IO_POLL);
    };
    out.try_reserve_exact(len - have)
        .map_err(|_| "segment assembly allocation refused")?;
    // Bulk initialization also on unoptimized builds: resize's element loop
    // otherwise delays dispatch of every continuation behind the full tail.
    while out.len() < len {
        let n = (len - out.len()).min(ZEROS.len());
        out.extend_from_slice(ZEROS.get(..n).ok_or("invalid segment tail")?);
    }
    let ranges = split_ranges(
        u64::try_from(have).map_err(|_| "probe size overflow")?,
        total,
        throttle.parts(),
    );
    let fill = |a, b, dst: &mut [u8]| {
        with_retries(RANGE_ATTEMPTS, deadline, stop, throttle, || {
            let response = segment_response(agent, url, Some((a, b)), throttle)?;
            if response.status().as_u16() != 206 {
                return Err(Failure::status("range", response.status().as_u16()));
            }
            if interval(&response)? != (a, b, total) {
                return Err(Failure::retry(
                    "range did not match segment plan".to_owned(),
                ));
            }
            read_part(response.into_body().into_reader(), dst)
        })
    };
    assemble_parts(&mut out, have, &ranges, throttle, &fill)?;
    Ok((out, true))
}

fn assemble_parts(
    out: &mut [u8],
    have: usize,
    ranges: &[(u64, u64)],
    throttle: &Throttle,
    fill: &(impl Fn(u64, u64, &mut [u8]) -> Result<(), String> + Sync),
) -> Result<(), String> {
    let mut inline = Vec::new();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        let mut tail = out.get_mut(have..).ok_or("invalid probe length")?;
        for &(a, b) in ranges {
            let size = usize::try_from(b - a + 1).map_err(|_| "range size overflow")?;
            let (part, rest) = tail
                .split_at_mut_checked(size)
                .ok_or("invalid segment partition")?;
            tail = rest;
            if let Some(permit) = RangePermit::acquire(
                &HOST_RANGES,
                HOST_RANGE_WORKERS,
                &throttle.active_ranges,
                SOURCE_RANGE_WORKERS,
                1,
            ) {
                if let Ok(handle) = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let _permit = permit;
                    fill(a, b, part)
                }) {
                    handles.push(handle);
                    continue;
                }
            }
            inline.push((a, b));
        }
        let mut result = Ok(());
        for handle in handles {
            result = result.and(
                handle
                    .join()
                    .unwrap_or_else(|_| Err("range thread panicked".to_owned())),
            );
        }
        result
    })?;
    for (a, b) in inline {
        throttle.range_inline.fetch_add(1, Ordering::Relaxed);
        let start = usize::try_from(a).map_err(|_| "range start overflow")?;
        let end = usize::try_from(b).map_err(|_| "range end overflow")?;
        fill(
            a,
            b,
            out.get_mut(start..=end).ok_or("invalid inline interval")?,
        )?;
    }
    Ok(())
}

/// The origin URLs one coordinator works against.
struct Origin<'a> {
    id: &'a str,
    /// Raw evidence feed; `None` when this source is not observed.
    journal: Option<crate::event_journal::JournalFeed>,
    agent: &'a ureq::Agent,
    /// The playlist as requested (reloads start here).
    playlist: &'a url::Url,
    segment_mode: SegmentMode,
}

/// A finished segment download: `(bytes, ranged, wall)` or the error.
type SegmentResult = Result<(Vec<u8>, bool, Duration, DownloadSlot<'static>), String>;

/// The coordinator's bookkeeping, separated from its I/O so it can be tested.
#[derive(Default)]
struct Schedule {
    next_seq: Option<u64>,
    /// Origin sequence expected at publication, independent of playlist reloads.
    expected: Option<u64>,
    /// Every segment not yet published or skipped, in order.
    order: VecDeque<OriginSegment>,
    /// The subset of `order` not yet dispatched.
    queued: VecDeque<OriginSegment>,
    done: BTreeMap<u64, SegmentResult>,
    /// The next published segment follows lost media.
    gap: bool,
}

impl Schedule {
    /// Absorb a reloaded playlist. Returns the segments lost to expiry, or
    /// `None` when the sequence ran backwards (the origin restarted).
    fn absorb(&mut self, playlist: OriginPlaylist) -> Option<u64> {
        // Start three segments from the live edge (RFC 8216 §6.3.3).
        let segments = playlist.segments;
        // Validate the ordered window before retiring any queued segments.
        if let Some(last) = segments.last() {
            last.seq.checked_add(1)?;
        }
        let start = *self.next_seq.get_or_insert_with(|| {
            let edge = segments.len().saturating_sub(3);
            segments.get(edge).map_or(0, |s| s.seq)
        });
        let window = u64::try_from(WINDOW).unwrap_or(u64::MAX);
        if segments
            .last()
            .is_some_and(|s| s.seq.saturating_add(window) < start)
        {
            return None;
        }
        let mut lost = 0;
        if let Some(oldest) = segments.first().map(|s| s.seq) {
            // Undispatched segments that left the playlist are gone: asking for
            // them only costs time the next segment needs. Dispatched ones stay
            // in `order`: they may well still complete.
            // Dispatch is FIFO: queued is the suffix of order. Drain only
            // its expired prefix, even on a large jump after a stalled head.
            let dispatched = self.order.len() - self.queued.len();
            let expired = self.queued.iter().take_while(|s| s.seq < oldest).count();
            self.queued.drain(..expired);
            self.order.drain(dispatched..dispatched + expired);
            lost += u64::try_from(expired).unwrap_or(0);
            if oldest > start {
                lost += oldest - start;
                self.next_seq = Some(oldest);
            }
        }
        let expected = *self.expected.get_or_insert(start);
        let from = self.next_seq.unwrap_or(start);
        for s in segments.into_iter().filter(|s| s.seq >= from) {
            self.next_seq = Some(s.seq.checked_add(1)?);
            self.order.push_back(s.clone());
            self.queued.push_back(s);
        }
        self.gap |= self.order.front().is_some_and(|s| s.seq != expected);
        Some(lost)
    }

    /// A completion queued behind a slower head still owns a slot. Include
    /// channel entries via `in_flight` until received by this coordinator.
    fn can_dispatch(&self, in_flight: usize, limit: usize) -> bool {
        in_flight < limit && in_flight.saturating_add(self.done.len()) < IN_FLIGHT
    }

    /// The next segment that can be published or skipped, with its result.
    fn pop_ready(&mut self) -> Option<(OriginSegment, SegmentResult)> {
        let result = self.done.remove(&self.order.front()?.seq)?;
        let mut segment = self.order.pop_front()?;
        segment.discontinuity |= self.gap || self.expected.is_some_and(|seq| seq != segment.seq);
        self.expected = segment.seq.checked_add(1);
        self.gap = result.is_err();
        Some((segment, result))
    }
}

/// The coordinator: reload the playlist, keep [`IN_FLIGHT`] segments
/// downloading, publish completed segments in order, skip ones that fail, and
/// give up after [`DEAD_ORIGIN`] without a published segment.
fn observe_playlist(
    gate: &ObservationGate,
    stop: &AtomicBool,
    metadata: &multiview_input::hls::PlaylistCueMetadata,
) {
    let mut owner = gate.lock().unwrap_or_else(PoisonError::into_inner);
    if !stop.load(Ordering::Acquire) {
        if let Some(observer) = owner.as_mut() {
            observer.observe(metadata);
        }
    }
}

#[allow(clippy::too_many_lines)]
// One sequential poll loop: reload, dispatch, collect, publish and liveness.
fn coordinate(
    origin: &Origin<'_>,
    first: OriginPlaylist,
    shared: &Arc<Shared>,
    stats: &Arc<FetchStats>,
    observation_active: &ObservationGate,
    dead_origin: Duration,
) {
    struct CancelReloadOnExit<'a>(&'a AtomicBool);
    impl Drop for CancelReloadOnExit<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    static TURNS: OnceLock<Mutex<Turns>> = OnceLock::new();
    static POOL: OnceLock<Arc<Pool>> = OnceLock::new();
    let _cancel_reload = CancelReloadOnExit(&shared.reload_stop);
    let id = origin.id;
    let mut playlist = Some(first);
    let mut sched = Schedule::default();
    let mut in_flight = 0_usize;
    let mut target = 6.0_f64;
    let mut next_reload = Instant::now();
    let mut reload = None::<mpsc::Receiver<Result<OriginPlaylist, String>>>;
    let mut last_progress = Instant::now();
    let mut ticket = None;
    let mut local_pressure = false;
    let (tx, rx) = mpsc::channel::<(u64, SegmentResult)>();
    while !shared.stop.load(Ordering::Acquire) {
        // (1) Playlist reload. A slow manifest must not block publication of
        // completed media (or occupy its download slots until HTTP times out).
        // At most one reload is outstanding per coordinator, outside the media pool.
        if playlist.is_none() && reload.is_none() && Instant::now() >= next_reload {
            let (tx, rx) = mpsc::channel();
            let agent = origin.agent.clone();
            let url = origin.playlist.clone();
            let stats = Arc::clone(stats);
            let stop = Arc::clone(&shared.reload_stop);
            let _ = std::thread::Builder::new().spawn_as(
                multiview_clocksys::ThreadClass::Media,
                move || {
                    let result =
                        fetch_playlist_until_stop(&agent, url.as_str(), &stats.throttle, &stop)
                            .map(|(p, _)| p);
                    let _ = tx.send(result);
                },
            );
            reload = Some(rx);
        }
        if let Some(result) = reload.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("playlist worker stopped".to_owned()))
            }
        }) {
            reload = None;
            match result {
                Ok(p) => playlist = Some(p),
                Err(e) => {
                    if let Some(observer) = observation_active
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_mut()
                    {
                        observer.mark_degraded();
                    }
                    tracing::warn!(source = %id, error = %e, "hls fetch: playlist reload failed");
                    next_reload = Instant::now() + Duration::from_secs(1);
                }
            }
        }
        if let Some(p) = playlist.take() {
            // Preserve metadata before scheduling consumes the original playlist.
            // A rejected backwards snapshot must not clear marker presence.
            let metadata = p.cue_metadata.clone();
            if let Some(journal) = &origin.journal {
                journal.offer(crate::event_journal::Observation::Playlist {
                    source: id.to_owned(),
                    text: Arc::clone(&p.text),
                    received_ns: crate::event_journal::wall_now_ns(),
                });
            }
            target = p.target_duration;
            shared.lock().target_duration = target;
            let Some(lost) = sched.absorb(p) else {
                if let Some(observer) = observation_active
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_mut()
                {
                    observer.mark_degraded();
                }
                shared.fail("media sequence ran backwards".to_owned());
                return;
            };
            // Outside both URL and window locks, with source service epoch fencing.
            observe_playlist(observation_active, &shared.stop, &metadata);
            if lost > 0 {
                stats.segments_skipped.fetch_add(lost, Ordering::Relaxed);
                tracing::warn!(source = %id, lost, "hls fetch: segments expired before fetch");
            }
            // Reload about every half target duration (RFC 8216 §6.3.4).
            next_reload = Instant::now() + Duration::from_secs_f64((target / 2.0).max(1.0));
        }
        // (2) Keep segments in flight.
        while sched.can_dispatch(in_flight, stats.throttle.in_flight()) {
            let Some(seg) = sched.queued.pop_front() else {
                break;
            };
            // Resolve against this snapshot's redirect target, not a later
            // reload. Keep a shared base rather than expanding every URI.
            let Some(url) = seg.base.as_ref().and_then(|base| base.join(&seg.uri).ok()) else {
                sched
                    .done
                    .insert(seg.seq, Err("bad segment URI".to_owned()));
                continue;
            };
            let admission = TURNS
                .get_or_init(Mutex::default)
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .admit(&DOWNLOADS, stats, &mut ticket, Instant::now());
            let Some(slot) = admission else {
                stats.admission_delays.fetch_add(1, Ordering::Relaxed);
                local_pressure = true;
                sched.queued.push_front(seg);
                break;
            };
            let agent = origin.agent.clone();
            let tx = tx.clone();
            let shared = Arc::clone(shared);
            let worker_stats = Arc::clone(stats);
            // A segment older than ~3 target durations has left the playlist.
            let deadline = Instant::now() + Duration::from_secs_f64(target * 3.0);
            let seq = seg.seq;
            let mode = origin.segment_mode;
            let key = seg.key.clone();
            let submitted = POOL.get_or_init(Arc::default).submit(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let t0 = Instant::now();
                    fetch_segment(
                        &agent,
                        url.as_str(),
                        deadline,
                        &shared.stop,
                        &worker_stats.throttle,
                        mode,
                    )
                    .and_then(|(mut bytes, ranged)| {
                        if let Some(key) = key {
                            key.open(
                                &agent,
                                seq,
                                &mut bytes,
                                deadline,
                                &shared.stop,
                                &worker_stats.throttle,
                            )?;
                        }
                        Ok((bytes, ranged, t0.elapsed(), slot))
                    })
                }))
                .unwrap_or_else(|_| Err("segment worker panicked".to_owned()));
                let _ = tx.send((seq, r));
            });
            if !submitted {
                stats.admission_delays.fetch_add(1, Ordering::Relaxed);
                local_pressure = true;
                sched.queued.push_front(seg);
                break;
            }
            in_flight += 1;
        }
        if sched.queued.is_empty() {
            ticket = None;
        }
        // (3) Collect results.
        // A reserved turn is not notified by another coordinator's results.
        // Recheck it promptly instead of leaving a newly free lane idle for
        // a full 200 ms. Normal and idle sources keep the slower poll.
        let poll_ms = if ticket.is_some() { 20 } else { 200 };
        let wait = if reload.is_some() {
            Duration::from_millis(poll_ms)
        } else {
            next_reload
                .saturating_duration_since(Instant::now())
                .clamp(Duration::from_millis(10), Duration::from_millis(poll_ms))
        };
        if let Ok((seq, r)) = rx.recv_timeout(wait) {
            in_flight = in_flight.saturating_sub(1);
            sched.done.insert(seq, r);
            while let Ok((seq, r)) = rx.try_recv() {
                in_flight = in_flight.saturating_sub(1);
                sched.done.insert(seq, r);
            }
        }
        // (4) Publish in order.
        while let Some((seg, result)) = sched.pop_ready() {
            match result {
                Ok((bytes, ranged, wall, _slot)) => {
                    let length = bytes.len();
                    let observation = origin.journal.as_ref().map(|journal| {
                        (
                            journal,
                            crate::event_journal::Observation::Segment {
                                source: id.to_owned(),
                                media_sequence: seg.seq,
                                uri: multiview_input::hls_journal::sanitize_uri(&seg.uri),
                                first_pts: multiview_input::hls_journal::first_pes_pts(&bytes),
                                pids: multiview_input::hls_journal::metadata_pids(&bytes),
                            },
                        )
                    });
                    if !shared.publish(seg.duration, seg.discontinuity, bytes) {
                        stats.window_refusals.fetch_add(1, Ordering::Relaxed);
                        stats.segments_skipped.fetch_add(1, Ordering::Relaxed);
                        sched.gap = true;
                        local_pressure = true;
                        continue;
                    }
                    if let Some((journal, item)) = observation {
                        journal.offer(item);
                    }
                    stats.record(length, seg.duration, wall, ranged);
                    stats.throttle.segment_ok();
                    local_pressure = false;
                    last_progress = Instant::now();
                }
                Err(e) => {
                    stats.segments_skipped.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(source = %id, seq = seg.seq, error = %e, "hls fetch: segment skipped");
                }
            }
        }
        // (5) Liveness: libav only sees a healthy loopback, so this is the one
        // place a dead origin can surface as a reconnect.
        if last_progress.elapsed() >= dead_origin {
            if local_pressure {
                tracing::warn!(source=%id,"hls fetch: local segment capacity exhausted");
                shared.fail("local segment capacity exhausted".to_owned());
                return;
            }
            tracing::warn!(source = %id, "hls fetch: no segment published, giving up on this connection");
            stats.bypass_next.store(true, Ordering::Release);
            shared.fail("no segment published".to_owned());
            return;
        }
    }
}

/// Serve the local playlist and segments over loopback HTTP/1.1 (keep-alive,
/// `Range` aware) until the fetcher stops.
fn spawn_server(source_id: &str, listener: TcpListener, shared: Arc<Shared>) -> Result<(), String> {
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("loopback nonblocking: {e}"))?;
    let id = source_id.to_owned();
    let active = Arc::new(AtomicUsize::new(0));
    std::thread::Builder::new()
        .name(format!("multiview-hls-srv-{source_id}"))
        .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
            while !shared.stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let Some(slot) = ConnectionSlot::acquire(&active) else {
                            refuse_connection(&stream);
                            continue;
                        };
                        let shared = Arc::clone(&shared);
                        // A failed spawn drops the closure, and the slot with it.
                        let _ = std::thread::Builder::new()
                            .name(format!("multiview-hls-conn-{id}"))
                            .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
                                let _slot = slot;
                                serve_connection(stream, &shared);
                            });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        })
        .map_err(|e| format!("spawn hls server: {e}"))?;
    Ok(())
}

/// One admitted connection, released when its thread ends.
struct ConnectionSlot<'a>(Arc<AtomicUsize>, &'a AtomicUsize);

impl<'a> ConnectionSlot<'a> {
    fn acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        Self::acquire_with(active, &ACTIVE_CONNECTIONS)
    }

    fn acquire_with(active: &Arc<AtomicUsize>, host: &'a AtomicUsize) -> Option<Self> {
        if active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        // Drop undoes both increments even on process-wide refusal.
        let slot = Self(Arc::clone(active), host);
        (host.fetch_add(1, Ordering::AcqRel) < PROCESS_CONNECTIONS).then_some(slot)
    }
}

impl Drop for ConnectionSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
        self.1.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Best-effort refusal on the accept thread, which must never block on a client.
fn refuse_connection(mut stream: &TcpStream) {
    if stream.set_nonblocking(true).is_ok() {
        let _ = stream.write(TOO_MANY_CONNECTIONS);
    }
}

/// Write `bytes`, giving up on shutdown, on [`WRITE_STALL`] without progress,
/// or at `deadline`. A socket timeout alone is not enough: any progress resets
/// it, so a trickling client could hold the buffer indefinitely.
fn write_bounded(w: &mut TcpStream, bytes: &[u8], stop: &AtomicBool, deadline: Instant) -> bool {
    let mut rest = bytes;
    let mut progressed = Instant::now();
    while !rest.is_empty() {
        let now = Instant::now();
        if stop.load(Ordering::Acquire)
            || now >= deadline
            || now.duration_since(progressed) >= WRITE_STALL
        {
            return false;
        }
        let chunk = rest.get(..WRITE_CHUNK.min(rest.len())).unwrap_or_default();
        match w.write(chunk) {
            Ok(0) => return false,
            Ok(written) => {
                rest = rest.get(written..).unwrap_or_default();
                progressed = Instant::now();
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return false,
        }
    }
    true
}

/// One outcome of reading a bounded request line.
enum LineRead {
    Line(Vec<u8>),
    /// EOF, socket fault, shutdown, or an expired deadline.
    Closed,
    /// The line or the whole request head exceeded its bound.
    TooLarge,
}

/// Limits and deadlines for one request head.
struct HeadBudget {
    /// When an idle keep-alive connection is dropped.
    idle_until: Instant,
    /// Set at the request's first byte: a continuous sender cannot extend it.
    request_until: Option<Instant>,
    bytes_left: usize,
}

impl HeadBudget {
    fn new() -> Self {
        Self {
            idle_until: Instant::now() + IDLE_TIMEOUT,
            request_until: None,
            bytes_left: MAX_HEAD_BYTES,
        }
    }

    fn expired(&self, now: Instant) -> bool {
        now >= self.request_until.unwrap_or(self.idle_until)
    }
}

/// Read one line without allocating past [`MAX_LINE_BYTES`], polling so that
/// shutdown and the deadlines apply even to a client that sends nothing.
fn read_bounded_line(
    reader: &mut impl BufRead,
    stop: &AtomicBool,
    budget: &mut HeadBudget,
) -> LineRead {
    let mut line = Vec::new();
    loop {
        let now = Instant::now();
        if stop.load(Ordering::Acquire) || budget.expired(now) {
            return LineRead::Closed;
        }
        let available = match reader.fill_buf() {
            Ok([]) => return LineRead::Closed,
            Ok(available) => available,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => return LineRead::Closed,
        };
        budget.request_until.get_or_insert(now + REQUEST_DEADLINE);
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        if line.len() + take > MAX_LINE_BYTES || take > budget.bytes_left {
            return LineRead::TooLarge;
        }
        line.extend_from_slice(available.get(..take).unwrap_or_default());
        reader.consume(take);
        budget.bytes_left -= take;
        if newline.is_some() {
            return LineRead::Line(line);
        }
    }
}

/// Send the 431, then discard a bounded amount of unread input. Closing with
/// bytes still queued makes the kernel send RST, which destroys the refusal
/// before the client reads it. Bounded by bytes and time, so a client that
/// keeps sending cannot hold the connection open.
fn refuse_head(writer: &mut TcpStream, reader: &mut BufReader<TcpStream>) {
    if writer.write_all(HEAD_TOO_LARGE).is_err()
        || writer.shutdown(std::net::Shutdown::Write).is_err()
    {
        return;
    }
    let deadline = Instant::now() + REFUSAL_DRAIN_DEADLINE;
    let mut left = REFUSAL_DRAIN_BYTES;
    let mut scratch = [0_u8; 4096];
    while left > 0 && Instant::now() < deadline {
        match std::io::Read::read(reader, &mut scratch) {
            Ok(0) => return,
            Ok(read) => left = left.saturating_sub(read),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return,
        }
    }
}

fn serve_connection(stream: TcpStream, shared: &Shared) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(IO_POLL));
    let _ = stream.set_write_timeout(Some(IO_POLL));
    let _ = stream.set_nodelay(true);
    let Ok(write_half) = stream.try_clone() else {
        return;
    };
    let mut writer = write_half;
    let mut reader = BufReader::new(stream);
    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let mut budget = HeadBudget::new();
        let request_line = match read_bounded_line(&mut reader, &shared.stop, &mut budget) {
            LineRead::Line(line) => String::from_utf8_lossy(&line).into_owned(),
            LineRead::Closed => return,
            LineRead::TooLarge => {
                refuse_head(&mut writer, &mut reader);
                return;
            }
        };
        let mut range: Option<(u64, Option<u64>)> = None;
        let mut close = false;
        let mut headers = 0_usize;
        loop {
            let line = match read_bounded_line(&mut reader, &shared.stop, &mut budget) {
                LineRead::Line(line) => line,
                LineRead::Closed => return,
                LineRead::TooLarge => {
                    refuse_head(&mut writer, &mut reader);
                    return;
                }
            };
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            headers += 1;
            if headers > MAX_HEADERS {
                refuse_head(&mut writer, &mut reader);
                return;
            }
            if let Some((k, v)) = line.split_once(':') {
                let v = v.trim();
                if k.eq_ignore_ascii_case("range") {
                    range = parse_range(v);
                } else if k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close") {
                    close = true;
                }
            }
        }
        let path = request_line.split_whitespace().nth(1).unwrap_or("");
        let path = path.strip_prefix(&shared.prefix).unwrap_or_default();
        let deadline = Instant::now() + RESPONSE_DEADLINE;
        let playlist;
        let lease;
        let body = if path == "/live.m3u8" {
            playlist = shared.playlist();
            playlist
                .as_ref()
                .map(|p| (p.as_bytes(), "application/vnd.apple.mpegurl"))
        } else {
            let seq = path
                .strip_prefix("/s/")
                .and_then(|p| p.strip_suffix(".ts"))
                .and_then(|n| n.parse().ok());
            let Ok(admitted) = seq.map_or(Ok(None), |n| shared.lease(n)) else {
                let _ = write_bounded(&mut writer, TOO_MANY_CONNECTIONS, &shared.stop, deadline);
                return;
            };
            lease = admitted;
            lease.as_ref().map(|l| (l.bytes.as_slice(), "video/mp2t"))
        };
        let ok = match body {
            Some((bytes, ctype)) => {
                write_body(&mut writer, bytes, ctype, range, &shared.stop, deadline)
            }
            None => write_bounded(
                &mut writer,
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                &shared.stop,
                deadline,
            ),
        };
        if !ok || close {
            return;
        }
    }
}

fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let spec = v.strip_prefix("bytes=")?;
    let (a, b) = spec.split_once('-')?;
    let a = a.trim().parse().ok()?;
    let b = b.trim();
    Some((a, if b.is_empty() { None } else { b.parse().ok() }))
}

fn write_body(
    w: &mut TcpStream,
    bytes: &[u8],
    ctype: &str,
    range: Option<(u64, Option<u64>)>,
    stop: &AtomicBool,
    deadline: Instant,
) -> bool {
    let len = u64::try_from(bytes.len()).unwrap_or(0);
    let (status, start, end) = match range {
        Some((a, b)) if a < len => (206, a, b.unwrap_or(len - 1).min(len - 1)),
        Some(_) if len > 0 => {
            let head = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n\r\n");
            return write_bounded(w, head.as_bytes(), stop, deadline);
        }
        _ => (200, 0, len.saturating_sub(1)),
    };
    let slice: &[u8] = if len == 0 {
        &[]
    } else {
        let (s, e) = (
            usize::try_from(start).unwrap_or(0),
            usize::try_from(end).unwrap_or(0),
        );
        bytes.get(s..=e).unwrap_or_default()
    };
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n",
        if status == 206 { "Partial Content" } else { "OK" },
        slice.len()
    );
    if status == 206 {
        let _ = write!(head, "Content-Range: bytes {start}-{end}/{len}\r\n");
    }
    head.push_str("\r\n");
    write_bounded(w, head.as_bytes(), stop, deadline)
        && write_bounded(w, slice, stop, deadline)
        && w.flush().is_ok()
}

#[cfg(test)]
#[allow(
    clippy::many_single_char_names,
    clippy::similar_names,
    clippy::indexing_slicing,
    clippy::format_push_string
)]
// reason: a compact fake origin and byte-range assertions in test code.
mod tests {
    use super::*;

    fn loopback_shared() -> Arc<Shared> {
        Arc::new(Shared {
            prefix: String::new(),
            reader_bytes: AtomicUsize::new(0),
            window: Mutex::new(Window {
                target_duration: 6.0,
                segments: VecDeque::new(),
                budget: WindowBudget::default(),
                next_local: 0,
                failed: None,
            }),
            ready: Condvar::new(),
            stop: AtomicBool::new(false),
            reload_stop: Arc::default(),
        })
    }

    fn loopback_client(shared: &Arc<Shared>) -> TcpStream {
        let listener = TcpListener::bind("[::1]:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        spawn_server("bounds", listener, Arc::clone(shared)).expect("server");
        let client = TcpStream::connect(address).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("client timeout");
        client
    }

    /// The whole response, or panic when the server never answers or closes.
    fn response_of(client: &mut TcpStream) -> String {
        let mut response = Vec::new();
        std::io::Read::read_to_end(client, &mut response).expect("server closed the connection");
        String::from_utf8_lossy(&response).into_owned()
    }

    fn retained(prefix: &str) -> usize {
        urls()
            .lock()
            .unwrap()
            .keys()
            .filter(|id| id.starts_with(prefix))
            .count()
    }

    #[test]
    fn churned_source_ids_do_not_accumulate() {
        let prefix = "churn-";
        for n in 0..multiview_config::MAX_ADMITTED_SOURCES * 4 {
            let id = format!("{prefix}{n}");
            let token = crate::pipeline::begin_live_lifecycle(&id);
            assert!(stats_for(&id, token).is_some());
            crate::pipeline::remove_live_lifecycle(&id);
        }
        assert_eq!(retained(prefix), 0, "removed ids must not be retained");
        // Review R2-04: every source-identity registry, not just the fetch map.
        assert_eq!(
            crate::pipeline::retained_lifecycle_ids(prefix),
            (0, 0),
            "removed ids must not be retained by the lifecycle or anchor registries"
        );
    }

    /// Review R3-02: a barrier-controlled interleaving that orders
    /// `remove_live_lifecycle` BETWEEN a worker's loop-top lifecycle check and
    /// its anchor-slot lookup — exactly the race the report names
    /// (`audio.rs` ~1111 stop/lifecycle check vs ~1133/1169 lookup, against
    /// removal at ~13994-14004 in the pre-fix numbering). Before the fix,
    /// `live_anchor_slot` is an unconditional allocating lookup, so the late
    /// lookup recreates the entry the removal just dropped and both
    /// registries retain it after the worker exits. The fixed, non-allocating
    /// `live_anchor_slot_for_lifecycle` must instead observe the removal and
    /// return `None`, so neither registry is ever recreated.
    #[test]
    fn a_late_lookup_after_removal_never_recreates_the_anchor_slot() {
        use std::sync::Barrier;

        let id = "late-lookup-removal-test";
        let lifecycle = crate::pipeline::begin_live_lifecycle(id);
        // Both registries hold the entry right after `begin_live_lifecycle`.
        assert_eq!(
            crate::pipeline::retained_lifecycle_ids(id),
            (1, 1),
            "begin_live_lifecycle must populate both registries"
        );

        // Two threads rendezvous at `start`, so the worker's lookup and the
        // removal are deterministically interleaved: the worker proceeds past
        // its own barrier wait only once the removal thread has also reached
        // its barrier, and removal completes (lock dropped) before the
        // worker's lookup call starts, because the worker then does a SECOND
        // wait that only the removal thread's completion releases.
        let start = Arc::new(Barrier::new(2));
        let removed = Arc::new(Barrier::new(2));

        let worker = {
            let start = Arc::clone(&start);
            let removed = Arc::clone(&removed);
            std::thread::spawn(move || {
                // Loop-top check: this lifecycle is still current.
                assert_eq!(crate::pipeline::live_lifecycle(id), lifecycle);
                start.wait();
                // Removal (on the other thread) runs here, between the
                // worker's own check above and its lookup below.
                removed.wait();
                // The late, lifecycle-checked lookup: the removal has already
                // happened, so this must see the retirement and return `None`
                // — never recreate the dropped slot.
                crate::pipeline::live_anchor_slot_for_lifecycle(id, lifecycle)
            })
        };

        start.wait();
        // `remove_live_lifecycle` advances to a NEW retirement token and then
        // drops the entry entirely — the worker's original `lifecycle` must
        // no longer be current after this returns.
        let retirement = crate::pipeline::remove_live_lifecycle(id);
        assert_ne!(
            retirement, lifecycle,
            "removal advances past the worker's epoch"
        );
        removed.wait();

        let lookup = worker.join().expect("worker thread must not panic");
        assert!(
            lookup.is_none(),
            "a lookup racing after removal must not recreate the slot"
        );
        assert_eq!(
            crate::pipeline::retained_lifecycle_ids(id),
            (0, 0),
            "both registries must stay empty after the late-lookup worker exits"
        );
    }

    #[test]
    fn a_readded_source_publishes_and_its_removed_lifecycle_stays_fenced() {
        let id = "readded-source-test";
        let old = crate::pipeline::begin_live_lifecycle(id);
        let old_stats = stats_for(id, old).expect("stats");
        crate::pipeline::remove_live_lifecycle(id);
        assert!(publish_url(id, old, "http://[::1]:1/live.m3u8").is_err());
        assert!(stats_for(id, old).is_none());
        assert_eq!(
            retained(id),
            0,
            "a stale worker must not recreate the entry"
        );
        // The lifecycle token continues across removal; publication must too.
        let new = crate::pipeline::begin_live_lifecycle(id);
        assert!(new > old);
        publish_url(id, new, "http://[::1]:2/live.m3u8").expect("re-added publish");
        assert_eq!(
            shared_url(id, new).as_deref(),
            Some("http://[::1]:2/live.m3u8")
        );
        assert_eq!(shared_url(id, old), None);
        assert!(publish_url(id, old, "http://[::1]:1/live.m3u8").is_err());
        let new_stats = stats_for(id, new).expect("stats");
        assert!(
            !Arc::ptr_eq(&old_stats, &new_stats),
            "a removal resets stats"
        );
        crate::pipeline::remove_live_lifecycle(id);
    }

    #[test]
    fn stats_survive_a_same_id_reconnect() {
        let id = "stats-reconnect-test";
        let first = crate::pipeline::begin_live_lifecycle(id);
        let before = stats_for(id, first).expect("stats");
        let second = crate::pipeline::begin_live_lifecycle(id);
        let after = stats_for(id, second).expect("stats");
        assert!(
            Arc::ptr_eq(&before, &after),
            "bypass/throttle state persists"
        );
        crate::pipeline::remove_live_lifecycle(id);
    }

    #[test]
    fn forgetting_an_old_generation_keeps_the_new_one() {
        let id = "forget-fence-test";
        let old = begin_generation(id);
        let new = begin_generation(id);
        forget_source(id, old);
        publish_url(id, new, "http://[::1]:3/live.m3u8").expect("newer lifecycle kept");
        forget_source(id, new);
        assert_eq!(retained(id), 0);
    }

    /// Large enough that a client which stops reading blocks the server's write
    /// however far the kernel grows the loopback socket buffers.
    const STALLING_SEGMENT: usize = 64 * 1024 * 1024;

    /// A server holding one large segment, plus the test's own handle to it.
    fn stalling_server() -> (Arc<Shared>, Arc<Vec<u8>>, TcpStream) {
        let shared = loopback_shared();
        shared.publish(6.0, false, vec![0; STALLING_SEGMENT]);
        let segment = shared.segment(0).expect("published segment");
        let mut client = loopback_client(&shared);
        client
            .write_all(b"GET /s/0.ts HTTP/1.1\r\n\r\n")
            .expect("request");
        await_count(
            &segment,
            3,
            Duration::from_secs(5),
            "connection took the segment",
        );
        (shared, segment, client)
    }

    fn await_count(segment: &Arc<Vec<u8>>, want: usize, within: Duration, what: &str) {
        let deadline = Instant::now() + within;
        while Arc::strong_count(segment) != want {
            assert!(
                Instant::now() < deadline,
                "{what}: {} references, wanted {want}",
                Arc::strong_count(segment)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn exact_whole_limit_does_not_double_to_probe_eof() {
        use std::io::Read as _;
        let limit = usize::try_from(MAX_SEGMENT_BYTES).expect("limit");
        let exact = read_whole(std::io::repeat(42).take(MAX_SEGMENT_BYTES), limit).expect("exact");
        assert_eq!((exact.len(), exact.capacity()), (limit, limit));
        assert_eq!(exact.last(), Some(&42));
        drop(exact);
        let mut over = std::io::repeat(42).take(MAX_SEGMENT_BYTES + 2);
        assert!(read_whole(&mut over, limit).expect_err("excess").fatal);
        assert_eq!(over.limit(), 1);
    }

    #[test]
    fn a_hot_coordinator_cannot_retake_a_waiting_peers_turn() {
        let host = AtomicUsize::new(PROCESS_DOWNLOADS);
        let mut turns = Turns::default();
        let now = Instant::now();
        let mut tickets = vec![None; 32];
        let sources: Vec<Arc<FetchStats>> = (0..32).map(|_| Arc::default()).collect();
        for (source, ticket) in sources.iter().zip(&mut tickets) {
            assert!(turns.admit(&host, source, ticket, now).is_none());
        }
        host.fetch_sub(1, Ordering::Relaxed);
        for i in 0..32 {
            let hot = (i + 31) % 32;
            assert!(
                turns
                    .admit(&host, &sources[hot], &mut tickets[hot], now)
                    .is_none(),
                "later arrival stole a turn"
            );
            let slot = turns
                .admit(&host, &sources[i], &mut tickets[i], now)
                .expect("next waiter");
            assert!(tickets[i].is_none());
            drop(slot);
        }
    }

    #[test]
    fn download_reservations_follow_results_until_handoff_or_abandonment() {
        static HOST: AtomicUsize = AtomicUsize::new(0);
        let sources: Vec<Arc<FetchStats>> = (0..17).map(|_| Arc::default()).collect();
        for _ in 0..1000 {
            let (tx, rx) = mpsc::channel::<SegmentResult>();
            for i in 0..PROCESS_DOWNLOADS {
                let slot = DownloadSlot::acquire(&HOST, &sources[i % 16]).expect("admit");
                tx.send(Ok((vec![42], true, Duration::ZERO, slot)))
                    .expect("send");
            }
            assert!(DownloadSlot::acquire(&HOST, &sources[16]).is_none());
            assert_eq!(sources[16].active_downloads.load(Ordering::Relaxed), 0);
            let mut sched = Schedule::default();
            sched.done.insert(0, rx.recv().expect("receive"));
            assert!(DownloadSlot::acquire(&HOST, &sources[16]).is_none());
            drop(sched);
            let third = DownloadSlot::acquire(&HOST, &sources[1]).expect("recovered");
            drop(rx);
            assert_eq!(HOST.load(Ordering::Relaxed), 1);
            let a = DownloadSlot::acquire(&HOST, &sources[1]).expect("second");
            let b = DownloadSlot::acquire(&HOST, &sources[1]).expect("third");
            assert!(DownloadSlot::acquire(&HOST, &sources[1]).is_none());
            drop((a, b, third));
            assert_eq!(HOST.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn full_window_rolls_at_capacity_and_failed_replacement_preserves_playlist() {
        let host = Arc::new(AtomicUsize::new(0));
        for _ in 0..100 {
            let windows: Vec<_> = (0..16)
                .map(|_| {
                    let shared = loopback_shared();
                    shared.lock().budget = WindowBudget {
                        host: Arc::clone(&host),
                        limit: 16 * WINDOW * 4,
                        held: 0,
                    };
                    for _ in 0..WINDOW {
                        assert!(shared.publish(1.0, false, vec![0; 4]));
                    }
                    shared
                })
                .collect();
            for shared in &windows {
                let before = shared.playlist();
                assert!(!shared.publish(1.0, false, vec![0; 5]));
                assert_eq!(shared.playlist(), before);
                assert!(shared.publish(1.0, true, vec![42; 4]));
                assert!(shared.segment(0).is_none());
                assert!(shared
                    .playlist()
                    .expect("live")
                    .contains("#EXT-X-DISCONTINUITY"));
            }
            assert_eq!(host.load(Ordering::Relaxed), 16 * WINDOW * 4);
            assert!(windows[0].publish(1.0, false, vec![0; 3]));
            assert!(windows[1].publish(1.0, false, vec![0; 5]));
            drop(windows);
            assert_eq!(host.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn oversized_retained_capacity_never_reaches_the_playlist() {
        let shared = loopback_shared();
        shared.publish(6.0, false, vec![1]);
        let before = shared.playlist();
        let mut small = Vec::with_capacity(64 * 1024 * 1024 + 1);
        small.push(2);
        shared.publish(6.0, false, small);
        assert_eq!(shared.playlist(), before);
        assert!(shared.segment(1).is_none());
    }

    #[test]
    fn process_connection_saturation_releases_both_slots() {
        let host = AtomicUsize::new(0);
        let sources: Vec<_> = (0..17).map(|_| Arc::new(AtomicUsize::new(0))).collect();
        for _ in 0..100 {
            let mut slots = Vec::new();
            for source in sources.iter().take(16) {
                for _ in 0..MAX_CONNECTIONS {
                    slots.push(ConnectionSlot::acquire_with(source, &host).expect("within budget"));
                }
                assert!(ConnectionSlot::acquire_with(source, &host).is_none());
            }
            assert_eq!(host.load(Ordering::Relaxed), PROCESS_CONNECTIONS);
            assert!(ConnectionSlot::acquire_with(&sources[16], &host).is_none());
            assert_eq!(sources[16].load(Ordering::Relaxed), 0);
            slots.pop();
            assert!(ConnectionSlot::acquire_with(&sources[16], &host).is_some());
            drop(slots);
            assert_eq!(host.load(Ordering::Relaxed), 0);
            assert!(sources.iter().all(|s| s.load(Ordering::Relaxed) == 0));
        }
    }

    #[test]
    fn reader_pressure_refuses_new_pins_but_not_playlist_or_peer() {
        let shared = loopback_shared();
        let mut body = Vec::with_capacity(4096);
        body.extend_from_slice(b"test");
        let charge = body.capacity();
        shared.publish(6.0, false, body);
        let held = RangePermit::acquire(
            &ACTIVE_READER_BYTES,
            PROCESS_READER_BYTES,
            &shared.reader_bytes,
            READER_BYTES,
            READER_BYTES - charge,
        )
        .expect("reserve");
        let lease = shared.lease(0).expect("admit").expect("stored");
        assert_eq!(shared.reader_bytes.load(Ordering::Relaxed), READER_BYTES);
        let request = |s: &Arc<Shared>, path: &str| {
            let mut client = loopback_client(s);
            write!(
                client,
                "GET {path} HTTP/1.1\r\nRange: bytes=0-0\r\nConnection: close\r\n\r\n"
            )
            .expect("request");
            response_of(&mut client)
        };
        assert!(request(&shared, "/s/0.ts").starts_with("HTTP/1.1 503"));
        assert!(request(&shared, "/s/5.ts").starts_with("HTTP/1.1 404"));
        assert!(request(&shared, "/live.m3u8").starts_with("HTTP/1.1 206"));
        let peer = loopback_shared();
        peer.publish(6.0, false, vec![42]);
        assert!(request(&peer, "/s/0.ts").ends_with('*'));
        for _ in 0..WINDOW {
            shared.publish(6.0, false, vec![42]);
        }
        assert_eq!(lease.bytes.as_slice(), b"test");
        assert_eq!(shared.reader_bytes.load(Ordering::Relaxed), READER_BYTES);
        drop(lease);
        drop(held);
        assert_eq!(shared.reader_bytes.load(Ordering::Relaxed), 0);
        assert!(request(&shared, "/s/1.ts").ends_with('*'));
        shared.stop.store(true, Ordering::Release);
        peer.stop.store(true, Ordering::Release);
    }

    #[test]
    fn a_stalled_reader_releases_an_evicted_segment() {
        let (shared, segment, client) = stalling_server();
        for _ in 0..WINDOW {
            shared.publish(6.0, false, vec![0; 1]);
        }
        assert!(shared.segment(0).is_none(), "evicted from the window");
        // Only this test and the stalled connection still hold it.
        await_count(&segment, 2, Duration::from_secs(1), "eviction");
        await_count(
            &segment,
            1,
            WRITE_STALL * 3,
            "a stalled write kept the buffer",
        );
        drop(client);
        shared.stop.store(true, Ordering::Release);
    }

    #[test]
    fn a_trickling_reader_cannot_outlive_the_response_deadline() {
        let (shared, segment, mut client) = stalling_server();
        let trickling = Arc::new(AtomicBool::new(true));
        let keep_reading = Arc::clone(&trickling);
        let reader = std::thread::spawn(move || {
            let mut scratch = [0_u8; 4096];
            while keep_reading.load(Ordering::Acquire) {
                if !matches!(std::io::Read::read(&mut client, &mut scratch), Ok(n) if n > 0) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        // Progress keeps the stall timer quiet, so only the deadline can fire.
        await_count(
            &segment,
            2,
            RESPONSE_DEADLINE * 3,
            "a trickle held the buffer",
        );
        trickling.store(false, Ordering::Release);
        reader.join().expect("reader");
        shared.stop.store(true, Ordering::Release);
    }

    #[test]
    fn shutdown_interrupts_a_blocked_write() {
        let (shared, segment, client) = stalling_server();
        shared.stop.store(true, Ordering::Release);
        await_count(
            &segment,
            2,
            WRITE_STALL / 2,
            "shutdown left the write blocked",
        );
        drop(client);
    }

    #[test]
    fn connections_past_the_cap_are_refused_and_a_freed_slot_is_reused() {
        let shared = loopback_shared();
        let listener = TcpListener::bind("[::1]:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        spawn_server("flood", listener, Arc::clone(&shared)).expect("server");
        let answered = |client: &mut TcpStream| {
            client.write_all(b"GET /missing HTTP/1.1\r\n\r\n").is_ok() && {
                let mut scratch = [0_u8; 256];
                matches!(std::io::Read::read(client, &mut scratch), Ok(n)
                    if String::from_utf8_lossy(scratch.get(..n).unwrap_or_default())
                        .starts_with("HTTP/1.1 404"))
            }
        };
        let connect = || {
            let client = TcpStream::connect(address).expect("connect");
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            client
        };
        let mut held: Vec<TcpStream> = (0..MAX_CONNECTIONS).map(|_| connect()).collect();
        for client in &mut held {
            assert!(answered(client), "connections within the cap are served");
        }
        let mut over = connect();
        assert!(!answered(&mut over), "a connection past the cap was served");
        held.pop();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if answered(&mut connect()) {
                break;
            }
            assert!(Instant::now() < deadline, "a freed slot was never reused");
            std::thread::sleep(Duration::from_millis(20));
        }
        shared.stop.store(true, Ordering::Release);
    }

    #[test]
    fn an_unterminated_request_line_is_refused_at_its_bound() {
        let shared = loopback_shared();
        let mut client = loopback_client(&shared);
        client
            .write_all(&vec![b'a'; MAX_LINE_BYTES * 4])
            .expect("send");
        assert!(response_of(&mut client).starts_with("HTTP/1.1 431"));
        shared.stop.store(true, Ordering::Release);
    }

    #[test]
    fn an_unterminated_header_line_is_refused_at_its_bound() {
        let shared = loopback_shared();
        let mut client = loopback_client(&shared);
        client
            .write_all(b"GET /live.m3u8 HTTP/1.1\r\nX-Long: ")
            .expect("send");
        client
            .write_all(&vec![b'a'; MAX_LINE_BYTES * 4])
            .expect("send");
        assert!(response_of(&mut client).starts_with("HTTP/1.1 431"));
        shared.stop.store(true, Ordering::Release);
    }

    #[test]
    fn too_many_headers_are_refused() {
        let shared = loopback_shared();
        let mut client = loopback_client(&shared);
        let mut head = String::from("GET /live.m3u8 HTTP/1.1\r\n");
        for index in 0..=MAX_HEADERS {
            let _ = write!(head, "X-{index}: 1\r\n");
        }
        client.write_all(head.as_bytes()).expect("send");
        assert!(response_of(&mut client).starts_with("HTTP/1.1 431"));
        shared.stop.store(true, Ordering::Release);
    }

    #[test]
    fn many_legal_lines_cannot_exceed_the_head_budget() {
        let shared = loopback_shared();
        let mut client = loopback_client(&shared);
        let filler = "a".repeat(MAX_LINE_BYTES - 16);
        let mut head = String::from("GET /live.m3u8 HTTP/1.1\r\n");
        for index in 0..8 {
            let _ = write!(head, "X-{index}: {filler}\r\n");
        }
        client.write_all(head.as_bytes()).expect("send");
        assert!(response_of(&mut client).starts_with("HTTP/1.1 431"));
        shared.stop.store(true, Ordering::Release);
    }

    #[test]
    fn a_silent_connection_notices_shutdown() {
        let shared = loopback_shared();
        let mut client = loopback_client(&shared);
        client.write_all(b"GET /live").expect("partial request");
        std::thread::sleep(IO_POLL);
        shared.stop.store(true, Ordering::Release);
        assert_eq!(response_of(&mut client), "", "closed without a response");
    }

    const LIVE: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:30712\n#EXT-X-PROGRAM-DATE-TIME:2026-11-03T21:14:58.150Z\n#EXTINF:5.600,\na/1.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:5.600,\nhttps://cdn.example.net/2.ts?m=1\n";

    #[test]
    fn parses_a_live_media_playlist() {
        let p = parse_media_playlist(LIVE).expect("live playlist");
        assert!((p.target_duration - 6.0).abs() < f64::EPSILON);
        assert_eq!(p.segments.len(), 2);
        assert_eq!(p.segments[0].seq, 30712);
        assert_eq!(p.segments[0].uri, "a/1.ts");
        assert!(!p.segments[0].discontinuity);
        assert_eq!(p.segments[1].seq, 30713);
        assert!(p.segments[1].discontinuity);
        assert!((p.segments[1].duration - 5.6).abs() < 1e-9);
    }

    #[test]
    fn retains_original_cue_metadata_without_inventing_boundaries() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:41\n#EXT-X-ASSET:CAID=0x44495343\n#EXTINF:6,\na.ts\n";
        let p = parse_media_playlist(text).expect("live playlist");
        assert_eq!(p.cue_metadata.observations.len(), 1);
        assert_eq!(p.segments[0].seq, 41);
        assert_eq!(p.segments[0].uri, "a.ts");
    }

    #[test]
    fn original_metadata_observation_is_fetch_generation_fenced() {
        use crate::hls_event_observer::{HlsEventObserver, HlsEvidenceSink};
        use multiview_core::source_event::SourceEventObservation;
        struct Sink(Arc<Mutex<Vec<SourceEventObservation>>>);
        impl HlsEvidenceSink for Sink {
            fn try_observe(&mut self, o: SourceEventObservation) -> bool {
                self.0.lock().unwrap().push(o);
                true
            }
            fn mark_degraded(&mut self) {}
            fn retire(&mut self) {
                self.0.lock().unwrap().clear();
            }
        }
        let id = "observer-generation-test";
        let generation = begin_generation(id);
        let observations = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new(Mutex::new(Some(HlsEventObserver::new(
            id.into(),
            1,
            Sink(observations.clone()),
            8,
            256,
        ))));
        urls()
            .lock()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .observation_active = Some(Arc::downgrade(&active));
        let playlist = parse_media_playlist(
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-ASSET:CAID=original\n#EXTINF:6,\na.ts\n",
        )
        .unwrap();
        observe_playlist(&active, &AtomicBool::new(false), &playlist.cue_metadata);
        assert_eq!(
            observations.lock().unwrap()[0].asset_id.as_deref(),
            Some("original")
        );
        assert!(begin_generation(id) > generation);
        observe_playlist(
            &active,
            &AtomicBool::new(false),
            &multiview_input::hls::PlaylistCueMetadata::default(),
        );
        assert_eq!(observations.lock().unwrap().len(), 0);
    }

    #[test]
    fn incomplete_snapshots_are_not_absence_evidence() {
        for text in [
            "#EXTM3U\n",
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n",
            "#EXTM3U\n#EXTINF:6,\na.ts\n#EXTINF:6,\n",
            "#EXTM3U\n#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n#EXTINF:6,\na.ts\n",
        ] {
            assert!(parse_media_playlist(text).is_err(), "{text}");
        }
    }

    #[test]
    fn retirement_waits_for_batch_and_blocks_late_callbacks() {
        assert_retirement_fence(false);
    }

    #[test]
    fn drop_waits_for_batch_and_blocks_late_callbacks() {
        assert_retirement_fence(true);
    }

    fn assert_retirement_fence(drop_fetcher: bool) {
        use crate::hls_event_observer::{HlsEventObserver, HlsEvidenceSink};
        use multiview_core::source_event::SourceEventObservation;
        struct BlockingSink {
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
            evidence: Arc<Mutex<Vec<SourceEventObservation>>>,
        }
        impl HlsEvidenceSink for BlockingSink {
            fn try_observe(&mut self, o: SourceEventObservation) -> bool {
                self.entered.send(()).unwrap();
                self.release.recv().unwrap();
                self.evidence.lock().unwrap().push(o);
                true
            }
            fn mark_degraded(&mut self) {}
            fn retire(&mut self) {
                // Acquiring the URL lock here proves callbacks run outside it.
                // The test's bounded completion wait detects a lock-order deadlock.
                drop(urls().lock().unwrap());
                self.evidence.lock().unwrap().clear();
            }
        }
        let id = if drop_fetcher {
            "observer-drop-barrier-test"
        } else {
            "observer-barrier-test"
        };
        let generation = begin_generation(id);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let evidence = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Mutex::new(Some(HlsEventObserver::new(
            id.into(),
            1,
            BlockingSink {
                entered: entered_tx,
                release: release_rx,
                evidence: evidence.clone(),
            },
            8,
            256,
        ))));
        urls()
            .lock()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .observation_active = Some(Arc::downgrade(&gate));
        let worker_gate = gate.clone();
        let worker = std::thread::spawn(move || {
            let metadata = multiview_input::hls::MediaPlaylist::parse_cue_metadata(
                "#EXTM3U\n#EXT-X-ASSET:CAID=A\na.ts\n#EXT-X-ASSET:CAID=B\nb.ts\n",
            )
            .unwrap();
            observe_playlist(&worker_gate, &AtomicBool::new(false), &metadata);
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let drop_gate = gate.clone();
        let retirement = std::thread::spawn(move || {
            if drop_fetcher {
                let fetcher = HlsFetcher {
                    shared: Arc::new(Shared {
                        prefix: String::new(),
                        reader_bytes: AtomicUsize::new(0),
                        window: Mutex::new(Window {
                            target_duration: 6.0,
                            segments: VecDeque::new(),
                            budget: WindowBudget::default(),
                            next_local: 0,
                            failed: None,
                        }),
                        ready: Condvar::new(),
                        stop: AtomicBool::new(false),
                        reload_stop: Arc::default(),
                    }),
                    source_id: id.into(),
                    local_url: "http://[::1]:1/live.m3u8".into(),
                    generation,
                    observation_gate: drop_gate,
                };
                drop(fetcher);
            } else {
                begin_generation(id);
            }
            done_tx.send(()).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        release_tx.send(()).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        retirement.join().unwrap();
        observe_playlist(
            &gate,
            &AtomicBool::new(false),
            &multiview_input::hls::PlaylistCueMetadata::default(),
        );
        assert!(evidence.lock().unwrap().is_empty());
        assert!(gate.lock().unwrap().is_none());
    }

    #[test]
    fn rejects_what_it_cannot_serve() {
        assert_eq!(parse_media_playlist("nope"), Err(Unsupported::NotAPlaylist));
        assert_eq!(
            parse_media_playlist("#EXTM3U\n#EXTINF:6,\na.ts\n#EXT-X-ENDLIST\n"),
            Err(Unsupported::Vod)
        );
        assert_eq!(
            parse_media_playlist(
                "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:6,\na.ts\n"
            ),
            Err(Unsupported::Feature("EXT-X-KEY"))
        );
        assert!(
            parse_media_playlist("#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:6,\na.ts\n").is_ok()
        );
        assert_eq!(
            parse_media_playlist("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n"),
            Err(Unsupported::Master)
        );
    }

    #[test]
    fn only_a_standalone_none_key_declares_clear_media() {
        for tag in [
            "#EXT-X-KEY",
            "#EXT-X-KEY :METHOD=NONE",
            "#EXT-X-KEY:",
            "#EXT-X-KEY:METHOD=NONEOTHER",
            "#EXT-X-KEY:NOTMETHOD=NONE",
            "#EXT-X-KEY:METHOD=\"NONE\"",
            "#EXT-X-KEY:METHOD=NONE,METHOD=NONE",
            "#EXT-X-KEY:METHOD=AES-128,METHOD=NONE",
            "#EXT-X-KEY:METHOD=NONE,IV=0x01",
            "#EXT-X-KEY:METHOD=NONE,KEYFORMAT=\"identity\"",
            "#EXT-X-KEY:METHOD=NONE,URI=\"broken",
            "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key?METHOD=NONE\"",
            "#EXT-X-KEY:URI=\"key,METHOD=NONE\"",
        ] {
            let text = format!("#EXTM3U\n#EXTINF:1,\na.ts\n{tag}\n#EXTINF:1,\nb.ts\n");
            assert_eq!(
                parse_media_playlist(&text),
                Err(Unsupported::Feature("EXT-X-KEY")),
                "{tag}"
            );
        }
        let clear = "#EXTM3U\r\n#EXT-X-KEY:METHOD=NONE\r\n#EXTINF:1,\r\na.ts\r\n";
        assert_eq!(parse_media_playlist(clear).unwrap().segments.len(), 1);
        assert!(parse_media_playlist(
            "#EXTM3U\n#EXT-X-KEY-INFO:vendor\n#EXT-X-MEDIA-SEQUENCE-INFO:vendor\na.ts\n"
        )
        .is_ok());
    }

    #[test]
    fn sequence_is_unambiguous_and_has_a_representable_successor() {
        let field = "#EXT-X-MEDIA-SEQUENCE:";
        for value in [
            "",
            "-1",
            "+1",
            "1.0",
            "000000000000000000001",
            "18446744073709551616",
            "18446744073709551615",
            "1\n#EXT-X-MEDIA-SEQUENCE:2",
            "1\na.ts\n#EXT-X-MEDIA-SEQUENCE:2",
        ] {
            let text = format!("#EXTM3U\n{field}{value}\n#EXTINF:1,\nb.ts\n");
            assert_eq!(
                parse_media_playlist(&text),
                Err(Unsupported::Feature("EXT-X-MEDIA-SEQUENCE"))
            );
        }
        let late = format!("#EXTM3U\na.ts\n{field}1\nb.ts\n");
        assert!(parse_media_playlist(&late).is_err());
        let high = format!("#EXTM3U\n{field}{}\na.ts\n", u64::MAX - 1);
        assert!(parse_media_playlist(&format!("{high}b.ts\n")).is_err());
        let mut schedule = Schedule::default();
        assert_eq!(
            schedule.absorb(parse_media_playlist(&high).unwrap()),
            Some(0)
        );
        assert_eq!(schedule.next_seq, Some(u64::MAX));
        assert_eq!(
            schedule.absorb(parse_media_playlist(&high).unwrap()),
            Some(0)
        );
        assert_eq!(schedule.queued.len(), 1);
        // Even a synthetic playlist bypassing the parser cannot wrap the cursor.
        let mut terminal = parse_media_playlist(&high).unwrap();
        terminal.segments[0].seq = u64::MAX;
        assert_eq!(schedule.absorb(terminal), None);
        assert_eq!(schedule.next_seq, Some(u64::MAX));
        assert_eq!(schedule.queued.len(), 1);
    }

    #[test]
    fn ranges_cover_the_rest_exactly() {
        assert_eq!(split_ranges(0, 10, 3), vec![(0, 3), (4, 6), (7, 9)]);
        assert_eq!(
            split_ranges(65_536, 65_538, 6),
            vec![(65_536, 65_536), (65_537, 65_537)]
        );
        assert_eq!(split_ranges(5, 5, 6), Vec::new());
        let r = split_ranges(65_536, 780_000, 6);
        assert_eq!(r.first().map(|x| x.0), Some(65_536));
        assert_eq!(r.last().map(|x| x.1), Some(779_999));
        assert!(r.windows(2).all(|w| w[0].1 + 1 == w[1].0));
        assert_eq!(content_range_total("bytes 0-65535/780000"), Some(780_000));
    }

    fn completed(byte: u8) -> (Vec<u8>, bool, Duration, DownloadSlot<'static>) {
        static TEST_SLOTS: AtomicUsize = AtomicUsize::new(0);
        let slot = DownloadSlot::acquire(&TEST_SLOTS, &Arc::default()).expect("test slot");
        (vec![byte], false, Duration::ZERO, slot)
    }

    fn listing(seqs: std::ops::Range<u64>) -> OriginPlaylist {
        OriginPlaylist {
            target_duration: 6.0,
            cue_metadata: multiview_input::hls::PlaylistCueMetadata::default(),
            text: Arc::from(""),
            segments: seqs
                .map(|seq| OriginSegment {
                    base: None,
                    key: None,
                    seq,
                    duration: 5.6,
                    discontinuity: false,
                    uri: format!("{seq}.ts"),
                })
                .collect(),
        }
    }

    #[test]
    fn schedule_starts_three_from_the_edge_and_takes_only_new_segments() {
        let mut sched = Schedule::default();
        assert_eq!(sched.absorb(listing(10..20)), Some(0));
        let seqs: Vec<u64> = sched.queued.iter().map(|s| s.seq).collect();
        assert_eq!(seqs, vec![17, 18, 19]);
        assert_eq!(sched.absorb(listing(11..21)), Some(0));
        assert_eq!(sched.queued.back().map(|s| s.seq), Some(20));
        assert_eq!(sched.queued.len(), 4, "no duplicates");
    }

    #[test]
    fn expired_undispatched_segments_count_as_lost_and_mark_a_gap() {
        let mut sched = Schedule::default();
        sched.absorb(listing(0..4));
        assert!(!sched.gap);
        // 1..=3 are queued; the playlist moved on past 1 and 2.
        assert_eq!(sched.absorb(listing(3..8)), Some(2));
        assert!(sched.gap);
        assert_eq!(sched.queued.front().map(|s| s.seq), Some(3));
        assert_eq!(sched.order.front().map(|s| s.seq), Some(3));
    }

    #[test]
    fn a_stalled_head_cannot_accumulate_completed_segments() {
        let mut sched = Schedule::default();
        sched.absorb(listing(0..3));
        for in_flight in 0..IN_FLIGHT {
            assert!(sched.can_dispatch(in_flight, IN_FLIGHT));
            sched.queued.pop_front();
        }
        for seq in [1, 2] {
            sched.done.insert(seq, Ok(completed(1)));
        }
        for start in 1..=10_000 {
            sched.absorb(listing(start..start + 3));
            assert!(!sched.can_dispatch(1, IN_FLIGHT));
            assert_eq!(sched.done.len(), 2);
            assert!(sched.pop_ready().is_none());
        }
        sched.done.insert(0, Ok(completed(0)));
        for expected in 0..3 {
            let (segment, _) = sched.pop_ready().expect("delayed prefix");
            assert_eq!(segment.seq, expected);
            assert!(!segment.discontinuity);
        }
        assert!(sched.can_dispatch(0, 1));
        assert!(!sched.can_dispatch(1, 1));
        for seq in 10_000..10_003 {
            assert_eq!(sched.queued.pop_front().expect("remaining").seq, seq);
            sched.done.insert(seq, Ok(completed(1)));
            let (segment, _) = sched.pop_ready().expect("live");
            assert_eq!(segment.discontinuity, seq == 10_000);
        }
    }

    #[test]
    fn expiry_after_a_dispatched_head_marks_the_successor_not_the_head() {
        let mut sched = Schedule::default();
        sched.absorb(listing(0..3));
        sched.queued.pop_front();
        assert_eq!(sched.absorb(listing(2..6)), Some(1));
        sched.done.insert(0, Ok(completed(0)));
        let (head, _) = sched.pop_ready().expect("oldest completes");
        assert!(
            !head.discontinuity && !sched.gap,
            "the gap is AFTER the dispatched head"
        );
        sched.queued.pop_front();
        sched.done.insert(2, Ok(completed(2)));
        let (next, _) = sched.pop_ready().expect("successor");
        assert!(next.discontinuity);
    }

    #[test]
    fn a_dispatched_segment_that_left_the_playlist_can_still_publish() {
        let mut sched = Schedule::default();
        sched.absorb(listing(0..3));
        // 0 is downloading (dispatched), 1 and 2 are queued.
        sched.queued.pop_front();
        assert_eq!(sched.absorb(listing(2..6)), Some(1), "only 1 is lost");
        sched.done.insert(0, Ok(completed(0)));
        assert_eq!(sched.pop_ready().map(|(seg, _)| seg.seq), Some(0));
        assert!(sched.done.is_empty());
    }

    #[test]
    fn a_sequence_that_ran_backwards_is_refused() {
        let mut sched = Schedule::default();
        sched.absorb(listing(1_000..1_004));
        assert_eq!(sched.absorb(listing(0..4)), None);
    }

    #[test]
    fn segments_publish_in_order_whatever_order_they_finish() {
        let mut sched = Schedule::default();
        sched.absorb(listing(0..3));
        sched.done.insert(2, Ok(completed(2)));
        assert!(sched.pop_ready().is_none(), "0 is not done");
        sched.done.insert(0, Ok(completed(0)));
        assert_eq!(sched.pop_ready().map(|(seg, _)| seg.seq), Some(0));
        sched.done.insert(1, Err("gone".to_owned()));
        assert!(sched.pop_ready().is_some_and(|(_, r)| r.is_err()));
        assert_eq!(sched.pop_ready().map(|(seg, _)| seg.seq), Some(2));
    }

    /// A one-route origin answering every request with `respond(n)` (the
    /// request number), counting requests.
    fn scripted(respond: impl Fn(u64) -> Vec<u8> + Send + Sync + 'static) -> (u16, Arc<AtomicU64>) {
        scripted_path(move |n, _| respond(n))
    }

    fn scripted_path(
        respond: impl Fn(u64, &str) -> Vec<u8> + Send + Sync + 'static,
    ) -> (u16, Arc<AtomicU64>) {
        let listener = TcpListener::bind("[::1]:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hits = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&hits);
        let respond = Arc::new(respond);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let count = Arc::clone(&count);
                let respond = Arc::clone(&respond);
                std::thread::spawn(move || {
                    let Ok(mut out) = stream.try_clone() else {
                        return;
                    };
                    let mut input = BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if input.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        loop {
                            let mut header = String::new();
                            if input.read_line(&mut header).unwrap_or(0) == 0 {
                                return;
                            }
                            if header.trim_end().is_empty() {
                                break;
                            }
                        }
                        let n = count.fetch_add(1, Ordering::SeqCst);
                        if out
                            .write_all(&respond(
                                n,
                                line.split_whitespace().nth(1).unwrap_or_default(),
                            ))
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        (port, hits)
    }

    fn reply(head: &str, body: &[u8]) -> Vec<u8> {
        let mut v = format!("{head}\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn moving_origin_manifest_stall_does_not_block_ready_segments() {
        exercise_manifest_stall(false);
    }

    #[test]
    fn dead_origin_cancels_stalled_manifest_before_guard_drops() {
        exercise_manifest_stall(true);
    }

    #[allow(clippy::too_many_lines)]
    fn exercise_manifest_stall(natural_failure: bool) {
        let reload_started = Arc::new(AtomicBool::new(false));
        let release_reload = Arc::new(AtomicBool::new(false));
        let final_reload_started = Arc::new(AtomicBool::new(false));
        let (release_final_reload, released) = std::sync::mpsc::sync_channel(1);
        let released = Mutex::new(released);
        let listings = AtomicU64::new(0);
        let (port, hits) = scripted_path({
            let reload_started = Arc::clone(&reload_started);
            let release_reload = Arc::clone(&release_reload);
            let final_reload_started = Arc::clone(&final_reload_started);
            move |_, path| {
                if path == "/live.m3u8" {
                    let start = match listings.fetch_add(1, Ordering::Relaxed) {
                        0 => 0,
                        1 => {
                            reload_started.store(true, Ordering::Release);
                            await_test_event(|| release_reload.load(Ordering::Acquire));
                            5
                        }
                        _ => {
                            final_reload_started.store(true, Ordering::Release);
                            let _ = released.lock().unwrap().recv();
                            return reply("HTTP/1.1 500 Internal Server Error", &[]);
                        }
                    };
                    let mut text = format!(
                        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{start}\n"
                    );
                    for seq in start..start + 3 {
                        let _ = writeln!(text, "#EXTINF:1,\n/{seq}.ts");
                    }
                    reply("HTTP/1.1 200 OK", text.as_bytes())
                } else {
                    // The first window completes after the next manifest GET
                    // starts, but before that GET returns its advanced window.
                    await_test_event(|| reload_started.load(Ordering::Acquire));
                    reply("HTTP/1.1 200 OK", path.as_bytes())
                }
            }
        });
        let url = url::Url::parse(&format!("http://[::1]:{port}/live.m3u8")).unwrap();
        let shared = loopback_shared();
        let stats = Arc::new(FetchStats::default());
        let agent = agent();
        let (first, _) = fetch_playlist(&agent, url.as_str(), &stats.throttle).unwrap();
        let coordinator = std::thread::spawn({
            let shared = Arc::clone(&shared);
            let stats = Arc::clone(&stats);
            move || {
                let origin = super::Origin {
                    id: "manifest-stall-test",
                    journal: None,
                    agent: &agent,
                    playlist: &url,
                    segment_mode: SegmentMode::Whole,
                };
                let deadline = if natural_failure {
                    Duration::from_secs(3)
                } else {
                    DEAD_ORIGIN
                };
                coordinate(&origin, first, &shared, &stats, &Mutex::new(None), deadline);
            }
        });
        let published_during_stall = await_test_event(|| shared.segment(2).is_some());
        release_reload.store(true, Ordering::Release);
        let recovered = await_test_event(|| shared.segment(5).is_some());
        let final_started = await_test_event(|| final_reload_started.load(Ordering::Acquire));
        let hits_at_stop = hits.load(Ordering::SeqCst);
        let stopped = if natural_failure {
            await_test_event(|| coordinator.is_finished())
        } else {
            shared.stop.store(true, Ordering::Release);
            await_test_event_for(Duration::from_secs(1), || coordinator.is_finished())
        };
        if !stopped {
            shared.stop.store(true, Ordering::Release);
            let _ = release_final_reload.try_send(());
        }
        coordinator.join().unwrap();
        if !natural_failure {
            assert!(shared
                .playlist()
                .unwrap()
                .contains("#EXT-X-DISCONTINUITY\n#EXTINF:1.000000,\n/s/3.ts"));
        }
        assert_eq!(shared.playlist().is_none(), natural_failure);
        assert!(shared.reload_stop.load(Ordering::Acquire));
        assert!(published_during_stall, "the manifest held completed media");
        assert!(recovered, "the newer origin window did not publish");
        assert!(final_started && stopped, "shutdown waited on the manifest");
        assert_eq!(stats.segments_skipped.load(Ordering::Relaxed), 2);
        for (local, origin) in [0, 1, 2, 5, 6, 7].into_iter().enumerate() {
            assert_eq!(
                shared
                    .segment(u64::try_from(local).unwrap())
                    .unwrap()
                    .as_slice(),
                format!("/{origin}.ts").as_bytes(),
            );
        }
        assert!(shared.lock().segments[3].discontinuity);
        let window = Arc::downgrade(&shared);
        drop(shared);
        assert!(
            window.upgrade().is_none(),
            "manifest worker pinned the window"
        );
        let _ = release_final_reload.try_send(());
        // The detached worker owns one stats reference while its I/O is in
        // flight. Its HTTP 500 must not trigger another GET after stop.
        assert!(await_test_event(|| Arc::strong_count(&stats) == 1));
        assert_eq!(hits.load(Ordering::SeqCst), hits_at_stop);
    }

    fn await_test_event(ready: impl Fn() -> bool) -> bool {
        await_test_event_for(Duration::from_secs(4), ready)
    }

    fn await_test_event_for(timeout: Duration, ready: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while !ready() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn encrypted_tags_use_strict_identity_attributes_and_reset_on_none() {
        let base = url::Url::parse("https://media.example/live/list?private-base").unwrap();
        let valid = "METHOD=AES-128,URI=\"key?private-key\"";
        let parse = |attrs: &str| {
            parse_at(&format!("#EXTM3U\n#EXT-X-KEY:{attrs}\n#EXTINF:1,\na.ts?private-media\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\nb.ts\n"), Some(&base))
        };
        let playlist = parse(valid).unwrap();
        assert!(playlist.segments[0].key.is_some());
        assert!(playlist.segments[1].key.is_none());
        assert!(!playlist.text.contains("private") && !playlist.text.contains("EXT-X-KEY"));
        assert!(!format!("{playlist:?} {:?}", playlist.segments[0].key).contains("private"));
        for attrs in [
            "URI=\"k\"",
            "METHOD=AES-128",
            "METHOD=NONE,URI=\"k\"",
            "METHOD=AES-128,URI=k",
            "METHOD=AES-128,URI=\"k",
            "METHOD=AES-128,URI=\"\"",
            "METHOD=AES-128,URI=\"//other.example/key\"",
            "METHOD=AES-128,URI=\"http://media.example/k\"",
            "METHOD=AES-128,URI=\"data:text/plain,test\"",
            "METHOD=AES-128,URI=\"k\"trailing",
            "METHOD=SAMPLE-AES,URI=\"key?METHOD=NONE\"",
        ] {
            assert_eq!(parse(attrs), Err(Unsupported::Feature("EXT-X-KEY")));
        }
        for extra in [
            "",
            "IV=0x",
            "IV=0x+1",
            "IV=\"0x01\"",
            "IV=0x123456789012345678901234567890123",
            "IV=0x01,IV=0x01",
            "URI=\"k\"",
            "METHOD=AES-128",
            "KEYFORMAT=\"unsupported\"",
            "KEYFORMATVERSIONS=\"2\"",
            "UNKNOWN=x",
        ] {
            assert_eq!(
                parse(&format!("{valid},{extra}")),
                Err(Unsupported::Feature("EXT-X-KEY"))
            );
        }
    }

    #[test]
    fn key_errors_and_invalid_ciphertext_never_publish_a_segment() {
        let (port, hits) = scripted_path(|_, path| match path {
            "/short" => reply("HTTP/1.1 200 OK", &[0; 15]),
            "/long" => reply("HTTP/1.1 200 OK", &[0; 17]),
            "/redirect" => reply("HTTP/1.1 302 Found\r\nLocation: /key", &[]),
            "/key" => reply("HTTP/1.1 200 OK", &1u128.to_be_bytes()),
            _ => reply("HTTP/1.1 403 Forbidden", b"private-canary"),
        });
        let base = url::Url::parse(&format!("http://[::1]:{port}/")).unwrap();
        let agent = agent();
        let open = |path: &str, mut bytes: Vec<u8>| {
            let key = encryption::parse(
                &format!("#EXT-X-KEY:METHOD=AES-128,URI=\"{path}\""),
                Some(&base),
            )
            .unwrap()
            .unwrap();
            key.open(
                &agent,
                41,
                &mut bytes,
                Instant::now() + Duration::from_secs(3),
                &AtomicBool::new(false),
                &Throttle::default(),
            )
        };
        for path in ["short", "long", "redirect", "forbidden?private-canary"] {
            let err = open(path, vec![0; 16]).unwrap_err();
            assert!(err.starts_with("key ") && !err.contains("private"));
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            4,
            "no key redirects or retries"
        );
        assert_eq!(open("key", vec![0; 16]), Err("encrypted segment invalid"));
        assert!(open("key", vec![0; 15]).is_err());
        assert!(open("key", vec![]).is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn encrypted_origin_feeds_two_readers_from_one_clear_window() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let (port, _) = scripted_path(move |_, path| {
            seen.lock().unwrap().push(path.to_owned());
            let body: &[u8] = match path {
                "/live" => return reply("HTTP/1.1 302 Found\r\nLocation: /media/index", &[]),
                "/media/index" => b"#EXTM3U\n#EXT-X-TARGETDURATION:30\n#EXT-X-MEDIA-SEQUENCE:41\n#EXT-X-KEY:METHOD=AES-128,URI=\"keys/a?x=a,b\"\n#EXTINF:30,\na.ts\n#EXTINF:30,\nb.ts\n#EXT-X-KEY:KEYFORMAT=\"identity\",URI=\"../k\",IV=0xBEEF,METHOD=AES-128\n#EXTINF:30,\nc.ts\n",
                "/media/keys/a?x=a,b" => &1u128.to_be_bytes(),
                "/k" => &2u128.to_be_bytes(),
                // Independent OpenSSL CBC vectors, keys 1/1/2, IVs 41/42/48879.
                "/media/a.ts" => &[197,20,162,228,11,229,141,171,156,53,220,218,71,127,21,218,178,167,162,152,28,10,184,13,63,236,17,121,202,8,1,44],
                "/media/b.ts" => &[160,26,176,245,82,7,190,28,249,40,70,74,151,137,231,64,236,10,252,51,116,159,249,251,102,224,85,4,244,162,98,134,254,112,130,111,81,207,71,37,182,150,0,9,252,251,192,86],
                "/media/c.ts" => &[248,42,133,32,169,220,116,147,172,30,202,55,120,140,212,149,16,194,64,219,15,78,229,122,125,4,144,236,96,80,55,123,177,120,128,21,98,224,80,204,177,13,89,163,174,0,211,83],
                _ => return reply("HTTP/1.1 404 Not Found", &[]),
            };
            reply("HTTP/1.1 200 OK", body)
        });
        let id = "encrypted-origin-fixture";
        let generation = begin_generation(id);
        let fetcher = HlsFetcher::start(
            id,
            &format!("http://[::1]:{port}/live"),
            &RequestHeaders::default(),
            &AtomicBool::new(false),
            generation,
        )
        .expect("encrypted live playlist");
        let deadline = Instant::now() + Duration::from_secs(5);
        while fetcher.shared.segment(2).is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let audio = shared_url(id, generation).unwrap();
        assert_eq!(audio, fetcher.local_url());
        for path in ["/live.m3u8", "/s/0.ts"] {
            let public = url::Url::parse(&audio).unwrap().join(path).unwrap();
            assert_eq!(agent().get(public.as_str()).call().unwrap().status(), 404);
        }
        for local in [audio.as_str(), fetcher.local_url()] {
            let agent = agent();
            let list = agent
                .get(local)
                .call()
                .unwrap()
                .into_body()
                .read_to_string()
                .unwrap();
            assert!(!list.contains("KEY") && !list.contains("keys/a"));
            let paths: Vec<_> = list.lines().filter(|line| !line.starts_with('#')).collect();
            assert_eq!(paths.len(), 3);
            for (path, expected) in paths.into_iter().zip([
                "synthetic MPEG transport frame!",
                "synthetic MPEG transport frame 42!",
                "synthetic MPEG transport frame 43!",
            ]) {
                let url = url::Url::parse(local).unwrap().join(path).unwrap();
                let bytes = agent
                    .get(url.as_str())
                    .call()
                    .unwrap()
                    .into_body()
                    .read_to_vec()
                    .unwrap();
                assert_eq!(bytes, expected.as_bytes());
            }
        }
        let hits = requests.lock().unwrap();
        for path in ["/media/a.ts", "/media/b.ts", "/media/c.ts", "/k"] {
            assert_eq!(hits.iter().filter(|s| *s == path).count(), 1);
        }
    }

    // FFmpeg's own HLS muxer supplies the ciphertext and sequence IVs. Decode
    // the original local playlist independently as the timestamp reference.
    fn encrypted_ts_fixture(dir: &std::path::Path) {
        std::fs::write(dir.join("test.key"), [7; 16]).unwrap();
        std::fs::write(dir.join("keyinfo"), "test.key\ntest.key\n").unwrap();
        let result = std::process::Command::new("ffmpeg")
            .current_dir(dir)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=96x64:r=25",
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000",
                "-t",
                "3",
            ])
            .args([
                "-threads",
                "1",
                "-c:v",
                "mpeg2video",
                "-bf",
                "0",
                "-g",
                "25",
                "-sc_threshold",
                "1000000000",
            ])
            .args([
                "-c:a",
                "mp2",
                "-b:a",
                "128k",
                "-f",
                "hls",
                "-start_number",
                "41",
                "-hls_time",
                "1",
            ])
            .args([
                "-hls_key_info_file",
                "keyinfo",
                "-hls_segment_filename",
                "%d.ts",
                "index.m3u8",
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn decoded_pts(path: &std::path::Path, stream: &str) -> Vec<i64> {
        let mut probe = std::process::Command::new("ffprobe");
        if path.extension().is_some_and(|ext| ext == "m3u8") {
            probe.args([
                "-allowed_extensions",
                "ts,key",
                "-protocol_whitelist",
                "file,crypto",
            ]);
        }
        let result = probe
            .args([
                "-v",
                "error",
                "-select_streams",
                stream,
                "-show_frames",
                "-show_entries",
                "frame=best_effort_timestamp",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
            .unwrap();
        assert!(
            result.status.success() && result.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let frames: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        frames["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["best_effort_timestamp"].as_i64().unwrap())
            .collect()
    }

    fn read_window(local: &str, dest: &std::path::Path) {
        let agent = agent();
        let list = agent
            .get(local)
            .call()
            .unwrap()
            .into_body()
            .read_to_string()
            .unwrap();
        assert!(!list.contains("#EXT-X-KEY"));
        assert_eq!(list.matches("#EXTINF:").count(), 3);
        let base = url::Url::parse(local).unwrap();
        let mut file = std::fs::File::create(dest).unwrap();
        for path in list.lines().filter(|s| !s.starts_with('#')) {
            let url = base.join(path).unwrap();
            assert_eq!(url.origin(), base.origin());
            let bytes = agent
                .get(url.as_str())
                .call()
                .unwrap()
                .into_body()
                .read_to_vec()
                .unwrap();
            assert_eq!(bytes.len() % 188, 0);
            file.write_all(&bytes).unwrap();
        }
    }

    #[test]
    fn shared_encrypted_transport_keeps_decoded_audio_and_video_on_one_clock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        encrypted_ts_fixture(root);
        let playlist = std::fs::read_to_string(root.join("index.m3u8")).unwrap();
        assert!(playlist.contains("METHOD=AES-128"));
        let live = playlist.replace("#EXT-X-ENDLIST", "");
        let segments = [41, 42, 43].map(|n| std::fs::read(root.join(format!("{n}.ts"))).unwrap());
        let hits = Arc::new(Mutex::new([0; 3]));
        let seen = Arc::clone(&hits);
        let (port, _) = scripted_path(move |_, path| {
            let body: &[u8] = match path {
                "/index.m3u8" => live.as_bytes(),
                "/test.key" => &[7; 16],
                _ => {
                    let Some(i) = ["/41.ts", "/42.ts", "/43.ts"]
                        .iter()
                        .position(|p| *p == path)
                    else {
                        return reply("HTTP/1.1 404 Not Found", &[]);
                    };
                    seen.lock().unwrap()[i] += 1;
                    &segments[i]
                }
            };
            reply("HTTP/1.1 200 OK", body)
        });
        let id = "shared-decoded-ts";
        let generation = begin_generation(id);
        let fetcher = HlsFetcher::start(
            id,
            &format!("http://[::1]:{port}/index.m3u8"),
            &RequestHeaders::default(),
            &AtomicBool::new(false),
            generation,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while fetcher.shared.segment(2).is_none() {
            assert!(Instant::now() < deadline, "missing encrypted segment");
            std::thread::sleep(Duration::from_millis(5));
        }
        let audio = shared_url(id, generation).unwrap();
        let a = root.join("audio.ts");
        let v = root.join("video.ts");
        read_window(&audio, &a);
        read_window(fetcher.local_url(), &v);
        assert_eq!(*hits.lock().unwrap(), [1; 3]);
        let audio = decoded_pts(&a, "a:0");
        let video = decoded_pts(&v, "v:0");
        let reference = root.join("index.m3u8");
        assert_eq!(audio, decoded_pts(&reference, "a:0"));
        assert_eq!(video, decoded_pts(&reference, "v:0"));
        // 90 kHz MPEG-TS clock: 25 fps and 1152 samples per 48 kHz MP2 frame.
        assert_eq!(video.len(), 75);
        assert_eq!(audio.len(), 125);
        assert!(video.windows(2).all(|w| w[1] - w[0] == 3600));
        assert!(audio.windows(2).all(|w| w[1] - w[0] == 2160));
        for pts in video {
            assert!(
                audio.iter().any(|t| t.abs_diff(pts) <= 2160),
                "no audio within one MP2 frame of {pts}"
            );
        }
    }

    /// bbc-news gzips its playlists even to clients that did not ask.
    #[test]
    fn a_gzipped_playlist_is_decoded() {
        let gz: Vec<u8> = vec![
            31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 83, 118, 141, 8, 241, 53, 14, 229, 82, 6, 210, 186,
            17, 186, 33, 142, 65, 238, 174, 33, 46, 161, 65, 142, 33, 158, 254, 126, 86, 166, 48,
            113, 95, 87, 23, 79, 71, 221, 96, 215, 192, 80, 87, 63, 103, 87, 43, 115, 176, 184,
            167, 159, 155, 149, 169, 158, 129, 14, 87, 162, 94, 73, 49, 23, 0, 175, 59, 19, 114,
            74, 0, 0, 0,
        ];
        let (port, _) = scripted(move |_| reply("HTTP/1.1 200 OK\r\nContent-Encoding: gzip", &gz));
        let (pl, _) = fetch_playlist(
            &agent(),
            &format!("http://[::1]:{port}/p.m3u8"),
            &Throttle::default(),
        )
        .expect("decoded");
        assert_eq!(pl.segments.len(), 1);
        assert_eq!(pl.segments[0].seq, 7);
    }

    #[test]
    fn a_429_pauses_requests_for_retry_after_and_halves_parallelism() {
        let (port, hits) = scripted(|n| {
            if n == 0 {
                reply("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1", b"")
            } else {
                reply("HTTP/1.1 200 OK", b"segment")
            }
        });
        let throttle = Throttle::default();
        assert_eq!(
            (throttle.parts(), throttle.in_flight()),
            (RANGE_PARTS, IN_FLIGHT)
        );
        let stop = AtomicBool::new(false);
        let t0 = Instant::now();
        let (body, _) = fetch_segment(
            &agent(),
            &format!("http://[::1]:{port}/s.ts"),
            Instant::now() + Duration::from_secs(10),
            &stop,
            &throttle,
            SegmentMode::Parallel,
        )
        .expect("fetched after the pause");
        assert_eq!(body, b"segment");
        assert!(
            t0.elapsed() >= Duration::from_secs(1),
            "waited out Retry-After"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "no request during the pause"
        );
        assert_eq!(throttle.limited.load(Ordering::Relaxed), 1);
        assert_eq!((throttle.parts(), throttle.in_flight()), (3, 2));
        for _ in 0..CLEAN_TO_RECOVER {
            throttle.segment_ok();
        }
        assert_eq!(throttle.parts(), RANGE_PARTS, "clean segments restore it");
    }

    #[test]
    fn a_403_is_not_retried() {
        let (port, hits) = scripted(|_| reply("HTTP/1.1 403 Forbidden", b""));
        let stop = AtomicBool::new(false);
        let err = fetch_segment(
            &agent(),
            &format!("http://[::1]:{port}/s.ts"),
            Instant::now() + Duration::from_secs(10),
            &stop,
            &Throttle::default(),
            SegmentMode::Parallel,
        )
        .expect_err("forbidden");
        assert!(err.contains("403"), "{err}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "one request, not a retry storm"
        );
    }

    #[test]
    fn throttle_halves_at_most_once_per_pause_and_bottoms_out() {
        let throttle = Throttle::default();
        throttle.penalize(Some(Duration::from_secs(5)));
        throttle.penalize(Some(Duration::from_secs(5)));
        assert_eq!(throttle.parts(), 3, "one burst, one halving");
        *throttle.until.lock().expect("lock") = None;
        throttle.penalize(None);
        *throttle.until.lock().expect("lock") = None;
        throttle.penalize(Some(Duration::from_secs(3_600)));
        assert_eq!((throttle.parts(), throttle.in_flight()), (1, 1));
        assert!(
            throttle.remaining() <= THROTTLE_MAX,
            "a huge Retry-After is capped"
        );
        assert_eq!(retry_after(" 7 "), Some(Duration::from_secs(7)));
        assert_eq!(retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    }

    #[test]
    fn shared_url_requires_exact_lifecycle_and_old_drop_cannot_erase_new() {
        let shared = Arc::new(Shared {
            prefix: String::new(),
            reader_bytes: AtomicUsize::new(0),
            window: Mutex::new(Window {
                target_duration: 6.0,
                segments: VecDeque::new(),
                budget: WindowBudget::default(),
                next_local: 0,
                failed: None,
            }),
            ready: Condvar::new(),
            stop: AtomicBool::new(false),
            reload_stop: Arc::default(),
        });
        let id = "shared-url-lifecycle-test";
        let a = begin_generation(id);
        let old = HlsFetcher {
            shared: Arc::clone(&shared),
            source_id: id.to_owned(),
            local_url: "http://[::1]:1/live.m3u8".to_owned(),
            generation: a,
            observation_gate: Arc::new(Mutex::new(None)),
        };
        publish_url(id, a, &old.local_url).expect("A publish");
        assert_eq!(shared_url(id, a).as_deref(), Some(old.local_url.as_str()));
        let b = begin_generation(id);
        assert_eq!(
            shared_url(id, b),
            None,
            "B starts before B fetch registration"
        );
        assert_eq!(shared_url(id, a), None, "A cannot be selected by B");
        let b_url = "http://[::1]:2/live.m3u8".to_owned();
        assert!(
            publish_url(id, a, &old.local_url).is_err(),
            "late A publish refused"
        );
        assert_eq!(shared_url(id, b), None);
        publish_url(id, b, &b_url).expect("B publish");
        drop(old);
        assert_eq!(shared_url(id, b), Some(b_url));
        assert!(shared.stop.load(Ordering::Acquire));
        urls().lock().expect("lock").remove(id);
    }

    /// #734: a kept fetcher reports to the connection that reads from it now,
    /// and to none once its source was replaced.
    #[test]
    fn a_kept_fetcher_reports_only_to_its_current_connection() {
        use crate::hls_event_observer::{HlsEventObserver, HlsEvidenceSink};
        use multiview_core::source_event::SourceEventObservation;
        struct Counting(Arc<AtomicU64>);
        impl HlsEvidenceSink for Counting {
            fn try_observe(&mut self, _: SourceEventObservation) -> bool {
                true
            }
            fn mark_degraded(&mut self) {}
            fn retire(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }

        let id = "kept-fetcher-observer-test";
        let generation = begin_generation(id);
        let fetcher = HlsFetcher {
            shared: Arc::new(Shared {
                prefix: String::new(),
                reader_bytes: AtomicUsize::new(0),
                window: Mutex::new(Window {
                    target_duration: 6.0,
                    segments: VecDeque::new(),
                    budget: WindowBudget::default(),
                    next_local: 0,
                    failed: None,
                }),
                ready: Condvar::new(),
                stop: AtomicBool::new(false),
                reload_stop: Arc::default(),
            }),
            source_id: id.to_owned(),
            local_url: "http://[::1]:1/live.m3u8".to_owned(),
            generation,
            observation_gate: Arc::new(Mutex::new(None)),
        };
        assert!(!fetcher.has_failed());
        fetcher.shared.fail("gone".to_owned());
        assert!(fetcher.has_failed());

        let observer = |retired: &Arc<AtomicU64>| {
            HlsEventObserver::new(
                id.to_owned(),
                generation,
                Counting(Arc::clone(retired)),
                8,
                64,
            )
        };
        let (first, second, late) = (Arc::default(), Arc::default(), Arc::default());
        fetcher.observe(observer(&first)).expect("first connection");
        assert_eq!(first.load(Ordering::Acquire), 0);
        fetcher.observe(observer(&second)).expect("next connection");
        assert!(first.load(Ordering::Acquire) > 0, "the old one is retired");
        assert_eq!(second.load(Ordering::Acquire), 0, "the new one is live");

        let _successor = begin_generation(id);
        assert!(fetcher.observe(observer(&late)).is_err());
        drop(fetcher);
        assert!(second.load(Ordering::Acquire) > 0);
        urls().lock().expect("lock").remove(id);
    }

    /// A per-connection bandwidth-limited origin, like one TCP flow over the
    /// lossy 300 ms path from mda001: each connection sends at most
    /// `bytes_per_sec`, after `latency` per request.
    struct Origin {
        port: u16,
        hits: Arc<AtomicU64>,
    }

    fn origin(body: Vec<u8>, bytes_per_sec: usize, latency: Duration, ranges: bool) -> Origin {
        let listener = TcpListener::bind("[::1]:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let body = Arc::new(body);
        let hits = Arc::new(AtomicU64::new(0));
        let h = Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let body = Arc::clone(&body);
                let hits = Arc::clone(&h);
                std::thread::spawn(move || {
                    let Ok(mut w) = stream.try_clone() else {
                        return;
                    };
                    let mut r = BufReader::new(stream);
                    loop {
                        let mut first = String::new();
                        if r.read_line(&mut first).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut range = None;
                        loop {
                            let mut l = String::new();
                            if r.read_line(&mut l).unwrap_or(0) == 0 {
                                return;
                            }
                            let l = l.trim_end().to_owned();
                            if l.is_empty() {
                                break;
                            }
                            if let Some(v) = l
                                .strip_prefix("Range: ")
                                .or_else(|| l.strip_prefix("range: "))
                            {
                                range = parse_range(v);
                            }
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(latency);
                        let len = u64::try_from(body.len()).expect("len");
                        let (status, a, b) = match range {
                            Some((a, b)) if ranges => (206, a, b.unwrap_or(len - 1).min(len - 1)),
                            _ => (200, 0, len - 1),
                        };
                        let slice =
                            &body[usize::try_from(a).expect("a")..=usize::try_from(b).expect("b")];
                        let mut head =
                            format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\n", slice.len());
                        if status == 206 {
                            head.push_str(&format!("Content-Range: bytes {a}-{b}/{len}\r\n"));
                        }
                        head.push_str("\r\n");
                        if w.write_all(head.as_bytes()).is_err() {
                            return;
                        }
                        for chunk in slice.chunks(bytes_per_sec / 20) {
                            if w.write_all(chunk).is_err() {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                });
            }
        });
        Origin { port, hits }
    }

    fn body(n: usize) -> Vec<u8> {
        (0..n).map(|i| u8::try_from(i % 251).unwrap_or(0)).collect()
    }

    #[test]
    fn assembly_writes_directly_into_one_maximum_segment() {
        let throttle = Throttle::default();
        let mut out = vec![0; usize::try_from(MAX_SEGMENT_BYTES).expect("max")];
        let base = out.as_ptr().addr();
        let written = AtomicUsize::new(0);
        let ranges = split_ranges(PROBE_BYTES, MAX_SEGMENT_BYTES, RANGE_PARTS);
        let have = usize::try_from(PROBE_BYTES).expect("prefix");
        assemble_parts(&mut out, have, &ranges, &throttle, &|a, b, dst| {
            assert_eq!(
                dst.as_ptr().addr(),
                base + usize::try_from(a).expect("offset")
            );
            assert_eq!(dst.len(), usize::try_from(b - a + 1).expect("length"));
            dst.fill(0x47);
            written.fetch_add(dst.len(), Ordering::Relaxed);
            Ok(())
        })
        .expect("assemble");
        assert_eq!(written.load(Ordering::Relaxed), out.len() - have);
        assert!(out.iter().take(have).all(|&b| b == 0));
        assert!(out.iter().skip(have).all(|&b| b == 0x47));
        assert_eq!(throttle.active_ranges.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn duplicate_or_oversized_probe_range_does_not_start_workers() {
        for headers in [
            "Content-Range: bytes 0-0/2\r\nContent-Range: bytes 0-0/2",
            "Content-Range: bytes 0-0/67108865",
            "Content-Range: bytes 2-2/3",
        ] {
            let (port, hits) = scripted(move |_| {
                reply(&format!("HTTP/1.1 206 Partial Content\r\n{headers}"), b"a")
            });
            let result = fetch_segment(
                &agent(),
                &format!("http://[::1]:{port}/s.ts"),
                Instant::now() + Duration::from_secs(5),
                &AtomicBool::new(false),
                &Throttle::default(),
                SegmentMode::Parallel,
            );
            assert!(result.is_err());
            assert_eq!(hits.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn exact_intervals_and_bodies_are_required() {
        assert_eq!(content_range("BYTES 1-2/3"), Some((1, 2, 3)));
        for malformed in [
            "items 0-1/2",
            "bytes 1-0/2",
            "bytes 0-2/2",
            "bytes 0-1/*",
            "bytes +0-1/2",
            "bytes 0-1/2, bytes 0-1/2",
            "bytes 0-1/18446744073709551616",
        ] {
            assert_eq!(content_range(malformed), None);
        }
        let mut bytes = [0; 2];
        assert!(read_part(&b"a"[..], &mut bytes).is_err());
        let mut excess = std::io::Cursor::new(vec![0; 1_000_000]);
        assert!(read_part(&mut excess, &mut bytes).is_err());
        assert_eq!(excess.position(), 3);
        read_part(&b"ok"[..], &mut bytes).expect("exact");
        assert_eq!(&bytes, b"ok");
    }

    #[test]
    fn permit_pressure_rolls_back_and_recovers_for_sixteen_sources() {
        let host = AtomicUsize::new(0);
        let sources: [AtomicUsize; 16] = std::array::from_fn(|_| AtomicUsize::new(0));
        let max = usize::try_from(MAX_SEGMENT_BYTES).expect("size");
        for _ in 0..1000 {
            let take =
                |s| RangePermit::acquire(&host, HOST_ASSEMBLY_BYTES, s, SOURCE_ASSEMBLY_BYTES, max);
            let mut held = Vec::new();
            for _ in 0..IN_FLIGHT {
                held.push(take(&sources[0]).expect("source quota"));
            }
            assert!(take(&sources[0]).is_none());
            for source in sources.iter().skip(1) {
                if let Some(permit) = take(source) {
                    held.push(permit);
                } else {
                    assert_eq!(source.load(Ordering::Relaxed), 0);
                }
            }
            assert_eq!(host.load(Ordering::Relaxed), HOST_ASSEMBLY_BYTES);
            drop(held);
            assert_eq!(host.load(Ordering::Relaxed), 0);
            assert!(sources.iter().all(|s| s.load(Ordering::Relaxed) == 0));
        }
    }

    #[test]
    fn saturated_workers_retry_changed_total_and_refusal_inline_without_splicing() {
        let (port, hits) = scripted(|n| match n {
            0 => reply(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/2",
                b"a",
            ),
            1 => reply(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-1/3",
                b"x",
            ),
            2 => reply("HTTP/1.1 200 OK", b"xy"),
            _ => reply(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-1/2",
                b"b",
            ),
        });
        let throttle = Throttle::default();
        throttle
            .active_ranges
            .store(SOURCE_RANGE_WORKERS, Ordering::Relaxed);
        let (bytes, ranged) = fetch_segment(
            &agent(),
            &format!("http://[::1]:{port}/s.ts"),
            Instant::now() + Duration::from_secs(10),
            &AtomicBool::new(false),
            &throttle,
            SegmentMode::Parallel,
        )
        .expect("inline");
        assert!(ranged);
        assert_eq!(bytes, b"ab");
        assert_eq!(hits.load(Ordering::Relaxed), 4);
        assert_eq!(throttle.range_inline.load(Ordering::Relaxed), 1);
        assert_eq!(throttle.limited.load(Ordering::Relaxed), 0);
        assert_eq!(throttle.assembly_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_repeated_prefix_is_not_a_valid_continuation() {
        let (port, hits) = scripted(|_| {
            reply(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/2",
                b"a",
            )
        });
        let result = fetch_segment(
            &agent(),
            &format!("http://[::1]:{port}/s.ts"),
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
            &Throttle::default(),
            SegmentMode::Parallel,
        );
        assert!(
            result.is_err(),
            "repeated byte accepted as a complete segment: {result:?}"
        );
        assert!(hits.load(Ordering::SeqCst) <= 1 + u64::from(RANGE_ATTEMPTS));
    }

    /// The mda001 condition: one flow at ~40 KB/s takes ~20 s for a 780 KB
    /// segment (0.3x real time for 5.6 s of media). Parallel ranges must fetch
    /// it intact several times faster.
    #[test]
    fn parallel_ranges_beat_a_slow_single_flow() {
        let data = body(780_000);
        let o = origin(data.clone(), 40_000, Duration::from_millis(150), true);
        let url = format!("http://[::1]:{}/seg.ts", o.port);
        let stop = AtomicBool::new(false);
        let t0 = Instant::now();
        let (got, ranged) = fetch_segment(
            &agent(),
            &url,
            Instant::now() + Duration::from_secs(60),
            &stop,
            &Throttle::default(),
            SegmentMode::Parallel,
        )
        .expect("fetch");
        let wall = t0.elapsed();
        assert!(ranged);
        assert_eq!(got, data, "reassembled intact");
        assert_eq!(o.hits.load(Ordering::SeqCst), 7, "probe + 6 ranges");
        // Single flow: ~19.5 s. Probe (~1.8 s) + 6 parallel (~3 s) ≈ 5 s.
        assert!(wall < Duration::from_secs(8), "took {wall:?}");
    }

    #[test]
    fn configured_whole_mode_uses_one_get_even_when_origin_supports_ranges() {
        let data = body(200_000);
        let o = origin(data.clone(), 2_000_000, Duration::ZERO, true);
        let url = format!("http://[::1]:{}/seg.ts", o.port);
        let (got, ranged) = fetch_segment(
            &agent(),
            &url,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
            &Throttle::default(),
            SegmentMode::for_source("cnn-usa", " , bbc , cnn-usa ,cnn-usa-backup"),
        )
        .expect("fetch");
        assert!(!ranged);
        assert_eq!(got, data);
        assert_eq!(o.hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            SegmentMode::for_source("cnn", "cnn-usa,cnn-usa-backup"),
            SegmentMode::Parallel
        );
        assert_eq!(
            SegmentMode::for_source("cnn-usa", ""),
            SegmentMode::Parallel
        );
    }

    #[test]
    fn an_origin_without_ranges_is_fetched_whole() {
        let data = body(200_000);
        let o = origin(data.clone(), 2_000_000, Duration::ZERO, false);
        let url = format!("http://[::1]:{}/seg.ts", o.port);
        let stop = AtomicBool::new(false);
        let (got, ranged) = fetch_segment(
            &agent(),
            &url,
            Instant::now() + Duration::from_secs(20),
            &stop,
            &Throttle::default(),
            SegmentMode::Parallel,
        )
        .expect("fetch");
        assert!(!ranged);
        assert_eq!(got, data);
        assert_eq!(o.hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_local_server_serves_the_window_with_ranges() {
        let shared = Arc::new(Shared {
            prefix: String::new(),
            reader_bytes: AtomicUsize::new(0),
            window: Mutex::new(Window {
                target_duration: 5.6,
                segments: VecDeque::new(),
                budget: WindowBudget::default(),
                next_local: 0,
                failed: None,
            }),
            ready: Condvar::new(),
            stop: AtomicBool::new(false),
            reload_stop: Arc::default(),
        });
        for i in 0..(WINDOW + 2) {
            shared.publish(5.6, i == 3, vec![u8::try_from(i).unwrap_or(0); 10]);
        }
        let listener = TcpListener::bind("[::1]:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        spawn_server("t", listener, Arc::clone(&shared)).expect("server");
        let a = agent();
        let (s, _, pl) = get(
            &a,
            &format!("http://[::1]:{port}/live.m3u8"),
            None,
            &Throttle::default(),
        )
        .expect("playlist");
        assert_eq!(s, 200);
        let pl = String::from_utf8(pl).expect("utf8");
        assert!(pl.contains("#EXT-X-MEDIA-SEQUENCE:2\n"), "{pl}");
        assert!(pl.contains("#EXT-X-TARGETDURATION:6\n"), "{pl}");
        assert!(
            pl.contains("#EXT-X-DISCONTINUITY\n#EXTINF:5.600000,\n/s/3.ts"),
            "{pl}"
        );
        assert_eq!(pl.matches("#EXTINF").count(), WINDOW, "bounded window");
        shared.fail("origin gone".to_owned());
        let (gone, _, _) = get(
            &a,
            &format!("http://[::1]:{port}/live.m3u8"),
            None,
            &Throttle::default(),
        )
        .expect("gone");
        assert_eq!(
            gone, 404,
            "a failed fetcher fails libav's reload, forcing a reconnect"
        );
        shared.lock().failed = None;
        let (s, _, seg) = get(
            &a,
            &format!("http://[::1]:{port}/s/9.ts"),
            None,
            &Throttle::default(),
        )
        .expect("seg");
        assert_eq!((s, seg), (200, vec![9_u8; 10]));
        let (s, total, part) = get(
            &a,
            &format!("http://[::1]:{port}/s/9.ts"),
            Some((4, 99)),
            &Throttle::default(),
        )
        .expect("range");
        assert_eq!((s, total, part.len()), (206, Some(10), 6));
        let (s, _, _) = get(
            &a,
            &format!("http://[::1]:{port}/s/0.ts"),
            None,
            &Throttle::default(),
        )
        .expect("evicted");
        assert_eq!(s, 404, "evicted segments are gone");
        shared.stop.store(true, Ordering::Release);
    }

    /// Serve a live playlist + one segment on loopback, recording every
    /// request's lower-cased header block keyed by path.
    #[allow(clippy::type_complexity)] // test helper: (port, recorded (path, headers))
    fn recording_origin() -> (u16, Arc<Mutex<Vec<(String, String)>>>) {
        recording_origin_on("[::1]:0")
    }

    /// [`recording_origin`] on one loopback family only (`127.0.0.1:0` or
    /// `[::1]:0`).
    #[allow(clippy::type_complexity)] // test helper: (port, recorded (path, headers))
    fn recording_origin_on(bind: &str) -> (u16, Arc<Mutex<Vec<(String, String)>>>) {
        let listener = TcpListener::bind(bind).expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    let Ok(mut out) = stream.try_clone() else {
                        return;
                    };
                    let mut input = BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if input.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let path = line.split(' ').nth(1).unwrap_or("").to_owned();
                        let mut headers = String::new();
                        loop {
                            let mut h = String::new();
                            if input.read_line(&mut h).unwrap_or(0) == 0 {
                                return;
                            }
                            if h.trim_end().is_empty() {
                                break;
                            }
                            headers.push_str(&h.to_ascii_lowercase());
                        }
                        log.lock().expect("log").push((path.clone(), headers));
                        let is_playlist = std::path::Path::new(&path)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("m3u8"));
                        let resp = if is_playlist {
                            reply(
                                "HTTP/1.1 200 OK",
                                b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:5.6,\nseg5.ts\n",
                            )
                        } else {
                            reply("HTTP/1.1 200 OK", &[0x47; 188])
                        };
                        if out.write_all(&resp).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (port, seen)
    }

    #[test]
    fn operator_user_agent_and_referer_ride_playlist_segment_and_master_requests() {
        let (port, seen) = recording_origin();
        let headers = RequestHeaders::new(Some("Opera/Test 9"), Some("https://ref.example/"));
        // The variant-pin master fetch.
        let (_, body) = fetch_text(
            &headers,
            &format!("http://[::1]:{port}/master.m3u8"),
            1 << 20,
        )
        .expect("master");
        assert!(body.starts_with("#EXTM3U"));
        // The loopback fetcher: playlist probe, reloads and the segment.
        let id = "hls-headers-test";
        let generation = begin_generation(id);
        let stop = AtomicBool::new(false);
        let fetcher = HlsFetcher::start(
            id,
            &format!("http://[::1]:{port}/live.m3u8"),
            &headers,
            &stop,
            generation,
        )
        .expect("fetcher");
        drop(fetcher);
        let log = seen.lock().expect("log");
        for want in ["/master.m3u8", "/live.m3u8", "/seg5.ts"] {
            let (_, h) = log
                .iter()
                .find(|(p, _)| p == want)
                .unwrap_or_else(|| panic!("no request for {want}"));
            assert!(h.contains("user-agent: opera/test 9\r\n"), "{want}: {h}");
            assert!(
                h.contains("referer: https://ref.example/\r\n"),
                "{want}: {h}"
            );
        }
    }

    /// `localhost` resolves to both loopback families here; `None` when it
    /// does not (a single-stack host cannot exercise the pin).
    fn dual_stack_localhost() -> bool {
        use std::net::ToSocketAddrs as _;
        let addrs: Vec<_> = ("localhost", 80)
            .to_socket_addrs()
            .map(Iterator::collect)
            .unwrap_or_default();
        addrs.iter().any(std::net::SocketAddr::is_ipv4)
            && addrs.iter().any(std::net::SocketAddr::is_ipv6)
    }

    /// Issue #498: a master signed for IPv4 is fetched over IPv4 only. The
    /// origin listens on 127.0.0.1 only and is addressed by a dual-stack name;
    /// the IPv4 pin reaches it for master, playlist and segment, and the IPv6
    /// pin never does (the fetcher does not fall back to the other family).
    #[test]
    fn a_family_pin_keeps_every_request_on_that_family() {
        if !dual_stack_localhost() {
            eprintln!("skipped: localhost is not dual-stack on this host");
            return;
        }
        let (port, seen) = recording_origin_on("127.0.0.1:0");
        let v4 = RequestHeaders::default().with_ip(IpPin::V4);
        let (_, body) = fetch_text(
            &v4,
            &format!("http://localhost:{port}/master.m3u8"),
            1 << 20,
        )
        .expect("v4-pinned master fetch reaches the v4-only origin");
        assert!(body.starts_with("#EXTM3U"));
        let id = "hls-family-pin-test";
        let generation = begin_generation(id);
        let stop = AtomicBool::new(false);
        let fetcher = HlsFetcher::start(
            id,
            &format!("http://localhost:{port}/live.m3u8"),
            &v4,
            &stop,
            generation,
        )
        .expect("v4-pinned fetcher reaches the v4-only origin");
        drop(fetcher);
        let paths: Vec<String> = seen
            .lock()
            .expect("log")
            .iter()
            .map(|(p, _)| p.clone())
            .collect();
        for want in ["/master.m3u8", "/live.m3u8", "/seg5.ts"] {
            assert!(paths.iter().any(|p| p == want), "no {want}: {paths:?}");
        }
        let before = paths.len();
        let v6 = RequestHeaders::default().with_ip(IpPin::V6);
        assert!(
            fetch_text(
                &v6,
                &format!("http://localhost:{port}/master.m3u8"),
                1 << 20
            )
            .is_err(),
            "a v6 pin must not reach a v4-only origin"
        );
        assert_eq!(seen.lock().expect("log").len(), before);

        // And the other way round: a v6-only origin, a v4 pin never reaches it.
        let (port6, seen6) = recording_origin_on("[::1]:0");
        assert!(fetch_text(&v4, &format!("http://localhost:{port6}/m.m3u8"), 1 << 20).is_err());
        assert!(seen6.lock().expect("log").is_empty());
        fetch_text(&v6, &format!("http://localhost:{port6}/m.m3u8"), 1 << 20)
            .expect("v6 pin reaches the v6-only origin");
    }

    /// Issue #498 end to end: a fake `yt-dlp` that is bot-checked over the
    /// default family and answers over `-4` with a master signed for
    /// `/ip/127.0.0.1/`. The engine's resolve (default `auto` family) retries
    /// over IPv4, records the IPv4 pin, and the fetcher, given only that pin
    /// and a dual-stack host name, reaches the IPv4-only origin.
    #[cfg(all(feature = "youtube", unix))]
    #[test]
    fn a_resolve_signed_for_v4_pins_the_fetch_to_v4() {
        use std::os::unix::fs::PermissionsExt as _;
        if !dual_stack_localhost() {
            eprintln!("skipped: localhost is not dual-stack on this host");
            return;
        }
        let (port, seen) = recording_origin_on("127.0.0.1:0");
        let dir = tempfile::tempdir().expect("tempdir");
        let bin = dir.path().join("yt-dlp");
        let master =
            format!("http://localhost:{port}/api/manifest/hls_variant/ip/127.0.0.1/live.m3u8");
        let json = format!(
            r#"{{"live_status":"is_live","formats":[{{"protocol":"m3u8_native","manifest_url":"{master}"}}]}}"#
        );
        let script = format!(
            "#!/bin/sh\ncase \" $* \" in *' -4 '*) echo '{json}' ;; *) echo \"ERROR: [youtube] x: Sign in to confirm you're not a bot\" >&2; exit 1 ;; esac\n"
        );
        std::fs::write(&bin, script).expect("write fake yt-dlp");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let resolved = crate::pipeline::resolve_youtube_master(
            "https://www.youtube.com/watch?v=x",
            bin.to_str(),
            None,
            None,
        )
        .expect("auto resolve retries over IPv4");
        assert_eq!(resolved.url, master);
        assert_eq!(resolved.pin, IpPin::V4);
        let id = "hls-youtube-v4-e2e";
        let generation = begin_generation(id);
        let stop = AtomicBool::new(false);
        let fetcher = HlsFetcher::start(
            id,
            &resolved.url,
            &RequestHeaders::default().with_ip(resolved.pin),
            &stop,
            generation,
        )
        .expect("the v4-pinned fetch reaches the v4-only origin");
        drop(fetcher);
        assert!(seen
            .lock()
            .expect("log")
            .iter()
            .any(|(p, _)| p.ends_with("seg5.ts")));
        forget_source(id, generation);
    }

    /// Issue #498: a pinned fetcher never takes the `bypass_next` exit (that
    /// lets libav open the origin unpinned); an unpinned one still does.
    #[test]
    fn a_pinned_source_ignores_the_libav_bypass() {
        let (port, _seen) = recording_origin();
        let id = "hls-family-bypass-test";
        let generation = begin_generation(id);
        let stats = stats_for(id, generation).expect("stats");
        let stop = AtomicBool::new(false);
        let url = format!("http://[::1]:{port}/live.m3u8");
        stats.bypass_next.store(true, Ordering::Release);
        let pinned = RequestHeaders::default().with_ip(IpPin::V6);
        let fetcher = HlsFetcher::start(id, &url, &pinned, &stop, generation)
            .expect("a pinned source keeps its fetcher");
        drop(fetcher);
        stats.bypass_next.store(true, Ordering::Release);
        let err = HlsFetcher::start(id, &url, &RequestHeaders::default(), &stop, generation)
            .err()
            .expect("an unpinned source bypasses once");
        assert!(err.contains("bypassed"), "{err}");
        forget_source(id, generation);
    }

    /// The audio rail's private fetcher serves the origin over loopback but
    /// never publishes a shared URL (the video rail owns that slot).
    #[test]
    fn a_private_fetcher_serves_without_publishing() {
        let (port, seen) = recording_origin();
        let id = "hls-private-fetch-test";
        let generation = begin_generation(id);
        let stop = AtomicBool::new(false);
        let fetcher = HlsFetcher::start_private(
            id,
            &format!("http://[::1]:{port}/live.m3u8"),
            &RequestHeaders::default().with_ip(IpPin::V6),
            &stop,
        )
        .expect("private fetcher");
        assert!(fetcher.local_url().starts_with("http://[::1]:"));
        assert_eq!(shared_url(id, generation), None, "nothing published");
        drop(fetcher);
        assert!(seen
            .lock()
            .expect("log")
            .iter()
            .any(|(p, _)| p == "/seg5.ts"));
        forget_source(id, generation);
    }

    #[test]
    fn request_headers_drop_control_characters() {
        let h = RequestHeaders::new(Some("ok\r\nX-Evil: 1"), Some("https://r/\n"));
        assert_eq!(h, RequestHeaders::default());
        assert!(RequestHeaders::new(Some("UA"), None).user_agent.is_some());
    }
}
