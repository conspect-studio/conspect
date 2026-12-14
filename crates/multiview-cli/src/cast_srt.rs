//! The engine half of the cast `SRT` rung (ADR-0114 slice 6, decisions 4, 5.7
//! and 6): the dedicated cast SRT listener, one registry subscription per cast
//! output that has an SRT attachment, and one bounded queue plus one writer
//! thread per attachment.
//!
//! ```text
//!   Android app --SRT(AES-256, stream id = one-time selector)--> [::]:port
//!        libsrt listen callback  -> Budgets -> Selectors (bounded table, no writes)
//!        accept thread           -> key state secured? -> redeem selector once
//!                                -> Registrar (token live + armed + same labels)
//!        feed worker (per output)-> identity gate per attachment, per window
//!                                -> Session::push (try-only, caps) -> writer thread
//!                                                                   -> MPEG-TS over SRT
//! ```
//!
//! Invariants #1 and #10 (design note: `docs/architecture/cast-srt-rung.md`):
//! nothing here runs on the output clock or the bake consumer. The feed worker
//! is woken by the registry's bounded hand-off and never waits for a viewer.
//! Every per-attachment queue is bounded by packet count, bytes AND age; when
//! any ceiling is reached everything queued is discarded and the session is
//! re-gated to the next keyframe (nothing grows, nothing blocks). A libsrt
//! send that cannot complete ends at the 5 s write deadline and closes the
//! attachment. The listen callback reads a bounded table and writes nothing.
//!
//! Audio: the program mix is the first (default) audio stream; every discrete
//! track the output carries is a further MPEG-TS audio PID, in order, with its
//! ISO-639 language in the PMT. At most [`MAX_SRT_AUDIO`] audio streams; a larger
//! set is left out of the ladder (HLS carries it), never truncated.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use multiview_config::cast::CastSrtConfig;
use multiview_control::cast_srt::{
    Budgets, CastSrt, Registrar, Selectors, SrtOffer, SrtTrack, KEY_LEN, MAX_SRT_AUDIO,
    MAX_SRT_CONNECTIONS, SELECTOR_TTL,
};
use multiview_control::cast_streams::identity::{CastAttachment, Component, GateRefusal};
use multiview_core::time::Rational;
use multiview_ffmpeg::{EncodedPacket, Muxer, StreamCodecParameters, StreamKind};
use multiview_srt_sys::{ListenGate, ListenerOptions, SrtListener, SrtSocket, LIVE_PAYLOAD};

use crate::output_window_registry::{EffectiveBinding, Subscription, WindowSubscriptionSlot};

/// Packets one attachment's queue holds (decision 6, "SRT attachment queue").
pub const QUEUE_PACKETS: usize = 512;
/// Bytes one attachment's queue holds: 8 MiB.
pub const QUEUE_BYTES: usize = 8 * 1024 * 1024;
/// Extra queue packets granted per audio stream beyond the first (a 6-track
/// output carries ~280 audio packets/s on top of the picture). The byte and
/// age ceilings are unchanged, so memory stays bounded by `QUEUE_BYTES`.
pub const QUEUE_PACKETS_PER_EXTRA_AUDIO: usize = 128;
/// Bounded `try_lock` attempts a push makes before it drops and re-gates.
const LOCK_SPINS: u32 = 16;
/// The oldest queued packet may be this old: 2 s.
pub const QUEUE_AGE: Duration = Duration::from_secs(2);
/// `SRTO_SNDBUF`: 2 MiB (libsrt's default is about 12 MiB).
pub const SEND_BUFFER_BYTES: u32 = 2 * 1024 * 1024;
/// A send that cannot complete within this closes the attachment.
const WRITE_DEADLINE: Duration = Duration::from_secs(5);
/// `SRTO_PEERIDLETIMEO`: 5 s of silence from the app ends the connection.
const PEER_IDLE_MS: u32 = 5_000;
/// Handshakes libsrt may queue between accepts (decision 5.7 table).
const LISTEN_BACKLOG: u16 = 16;
/// How long the feed worker parks between empty polls.
const FEED_PARK: Duration = Duration::from_millis(5);
/// A feed with no live attachment lingers this long before it retires.
const FEED_LINGER: Duration = Duration::from_secs(2);

/// One attachment's bounded hand-off to its writer thread.
struct Queue {
    packets: VecDeque<(Instant, EncodedPacket)>,
    bytes: usize,
    /// `false` until a video keyframe arrives (startup and after an overflow).
    open: bool,
    closed: bool,
    /// Set (without the lock) by a push that lost the race for it: the
    /// next locked operation clears the queue and re-gates to a keyframe.
    regate: bool,
}

/// One attached app: its queue, its writer's wake-up and its counters.
pub(crate) struct Session {
    attachment: Arc<CastAttachment>,
    queue: Mutex<Queue>,
    /// Packet ceiling of this attachment's queue.
    packet_cap: usize,
    wake: Condvar,
    stop: Arc<AtomicBool>,
    /// A push found the queue locked and dropped its packet.
    contended: AtomicBool,
    /// Queue overflows (everything discarded, re-gated to a keyframe).
    pub(crate) overflows: AtomicU64,
    /// Packets discarded for any reason (gate closed, overflow).
    pub(crate) dropped: AtomicU64,
    /// Packets the writer sent.
    pub(crate) written: AtomicU64,
}

impl Session {
    #[cfg(test)]
    fn new(attachment: Arc<CastAttachment>) -> Arc<Self> {
        Self::with_audio(attachment, 1)
    }

    /// A session for a program with `audio` audio streams.
    fn with_audio(attachment: Arc<CastAttachment>, audio: usize) -> Arc<Self> {
        let extra = audio.saturating_sub(1).min(MAX_SRT_AUDIO);
        Arc::new(Self {
            attachment,
            packet_cap: QUEUE_PACKETS + extra * QUEUE_PACKETS_PER_EXTRA_AUDIO,
            queue: Mutex::new(Queue {
                packets: VecDeque::new(),
                bytes: 0,
                open: false,
                closed: false,
                regate: false,
            }),
            wake: Condvar::new(),
            stop: Arc::new(AtomicBool::new(false)),
            contended: AtomicBool::new(false),
            overflows: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            written: AtomicU64::new(0),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// End the session: the writer wakes, aborts any blocked send and exits.
    fn close(&self) {
        self.stop.store(true, Ordering::Release);
        self.lock().closed = true;
        self.wake.notify_all();
    }

    fn is_dead(&self) -> bool {
        self.attachment.is_fenced() || self.lock().closed
    }

    /// Offer one packet. NEVER blocks and never grows past the ceilings:
    /// packets, bytes and age. A closed gate admits only a video keyframe;
    /// reaching a ceiling discards everything queued and closes the gate
    /// (resume at the next keyframe: dropping from the middle of a GOP would
    /// hand the muxer frames whose reference is gone).
    pub(crate) fn push(&self, packet: &EncodedPacket, now: Instant) {
        let key = matches!(packet.kind(), StreamKind::Video) && packet.is_keyframe();
        let size = packet.len();
        // The feed worker never WAITS for the writer: when the lock is held
        // (the writer is popping) this packet is dropped and the session is
        // flagged to re-gate to the next keyframe (invariant #10).
        // The lock is held only for a `VecDeque` operation (no I/O), so a
        // short bounded spin almost always wins it; a multi-track window
        // pushes several packets back to back and one lost race would
        // otherwise discard a whole GOP. Past the spin the packet is dropped
        // and the session re-gates (never an unbounded wait).
        let mut q = {
            let mut got = None;
            for spin in 0..LOCK_SPINS {
                match self.queue.try_lock() {
                    Ok(guard) => {
                        got = Some(guard);
                        break;
                    }
                    Err(std::sync::TryLockError::Poisoned(p)) => {
                        got = Some(p.into_inner());
                        break;
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        if spin + 1 < LOCK_SPINS {
                            std::thread::yield_now();
                        }
                    }
                }
            }
            let Some(guard) = got else {
                self.contended.store(true, Ordering::Release);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            };
            guard
        };
        if q.closed {
            return;
        }
        if self.contended.swap(false, Ordering::AcqRel) || q.regate {
            q.regate = false;
            q.packets.clear();
            q.bytes = 0;
            q.open = false;
        }
        // A packet that alone exceeds the byte ceiling is never queued.
        if size > QUEUE_BYTES {
            let n = u64::try_from(q.packets.len())
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            self.dropped.fetch_add(n, Ordering::Relaxed);
            self.overflows.fetch_add(1, Ordering::Relaxed);
            q.packets.clear();
            q.bytes = 0;
            q.open = false;
            return;
        }
        let stale = q
            .packets
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > QUEUE_AGE);
        if q.open
            && (q.packets.len() >= self.packet_cap
                || q.bytes.saturating_add(size) > QUEUE_BYTES
                || stale)
        {
            let n = u64::try_from(q.packets.len()).unwrap_or(u64::MAX);
            self.dropped.fetch_add(n, Ordering::Relaxed);
            self.overflows.fetch_add(1, Ordering::Relaxed);
            q.packets.clear();
            q.bytes = 0;
            q.open = false;
        }
        if !q.open {
            if !key {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            q.open = true;
        }
        q.bytes = q.bytes.saturating_add(size);
        q.packets.push_back((now, packet.clone()));
        drop(q);
        self.wake.notify_one();
    }

    /// The writer's blocking pop (bounded wait so it sees `stop`).
    fn pop(&self) -> Option<EncodedPacket> {
        let mut q = self.lock();
        loop {
            if q.closed {
                return None;
            }
            if let Some((at, packet)) = q.packets.pop_front() {
                q.bytes = q.bytes.saturating_sub(packet.len());
                // The age ceiling holds at dequeue too: after a blocked
                // write nothing older than QUEUE_AGE is sent; the whole queue
                // is discarded and the session re-gates to a keyframe.
                if Instant::now().saturating_duration_since(at) > QUEUE_AGE {
                    let n = u64::try_from(q.packets.len())
                        .unwrap_or(u64::MAX)
                        .saturating_add(1);
                    self.dropped.fetch_add(n, Ordering::Relaxed);
                    self.overflows.fetch_add(1, Ordering::Relaxed);
                    q.packets.clear();
                    q.bytes = 0;
                    q.open = false;
                    continue;
                }
                return Some(packet);
            }
            let (guard, _) = self
                .wake
                .wait_timeout(q, Duration::from_millis(100))
                .unwrap_or_else(PoisonError::into_inner);
            q = guard;
        }
    }

    /// Queue depth now (tests).
    #[cfg(test)]
    pub(crate) fn depth(&self) -> (usize, usize) {
        let q = self.lock();
        (q.packets.len(), q.bytes)
    }
}

/// One audio stream of the program.
#[derive(Clone)]
struct AudioSpec {
    kind: StreamKind,
    component: Component,
    params: StreamCodecParameters,
    time_base: Rational,
    /// Coded samples per frame (AAC: 1024), for the tick span.
    span: i64,
    /// ISO-639-2 code for the PMT, if the output declared a language.
    language: Option<String>,
    name: String,
}

/// What every muxer of a feed needs (cloned per session).
#[derive(Clone)]
struct StreamSpec {
    video: (StreamCodecParameters, Rational),
    /// Program mix first (the default), then the discrete tracks in order.
    audio: Vec<AudioSpec>,
}

/// The ISO-639-2 (three-letter) code for a language tag, or `None` when it is
/// not one this table or the tag itself can express. The MPEG-TS PMT language
/// descriptor carries exactly three letters.
fn iso639_2(tag: &str) -> Option<String> {
    let primary = tag.split(['-', '_']).next()?.to_ascii_lowercase();
    if !primary.chars().all(|c| c.is_ascii_lowercase()) {
        return None;
    }
    let three = match primary.as_str() {
        "en" => "eng",
        "es" => "spa",
        "fr" => "fra",
        "de" => "deu",
        "it" => "ita",
        "pt" => "por",
        "nl" => "nld",
        "sv" => "swe",
        "no" | "nb" => "nor",
        "da" => "dan",
        "fi" => "fin",
        "pl" => "pol",
        "cs" => "ces",
        "ru" => "rus",
        "uk" => "ukr",
        "tr" => "tur",
        "ar" => "ara",
        "he" => "heb",
        "hi" => "hin",
        "zh" => "zho",
        "ja" => "jpn",
        "ko" => "kor",
        other if other.len() == 3 => other,
        _ => return None,
    };
    Some(three.to_owned())
}

/// The stream layout of `binding` for an MPEG-TS mux, or `None` when the
/// rung cannot carry it (decision 3: left out, never an error): H.264 or HEVC
/// in Annex-B framing, then every carried AAC stream (program mix and discrete
/// tracks, with its `AudioSpecificConfig`), at most [`MAX_SRT_AUDIO`].
fn spec_of(binding: &EffectiveBinding) -> Option<StreamSpec> {
    use multiview_ffmpeg::NalFraming;
    if binding.video.framing != NalFraming::AnnexB {
        return None;
    }
    let carried: Vec<&crate::output_window_registry::AudioDescriptor> =
        binding.audio.iter().filter(|a| a.carried).collect();
    if carried.len() > MAX_SRT_AUDIO {
        return None;
    }
    let codec = match binding.video.codec_id.as_str() {
        "H264" => "h264",
        "HEVC" => "hevc",
        _ => return None,
    };
    let video = StreamCodecParameters::for_video(
        codec,
        binding.video.coded_width,
        binding.video.coded_height,
        &[],
    )
    .ok()?;
    let mut audio = Vec::with_capacity(carried.len());
    for a in carried {
        let component = match a.kind {
            StreamKind::Audio => Component::Audio,
            StreamKind::AudioTrack(_) => Component::Track(a.track.clone()),
            _ => return None,
        };
        let asc = a.config.as_deref()?;
        audio.push(AudioSpec {
            kind: a.kind,
            component,
            params: StreamCodecParameters::for_aac(a.sample_rate, a.channels, asc).ok()?,
            time_base: a.time_base,
            span: 1024,
            language: a.language.as_deref().and_then(iso639_2),
            name: a.title.clone().unwrap_or_else(|| a.track.clone()),
        });
    }
    Some(StreamSpec {
        video: (video, binding.video.time_base),
        audio,
    })
}

/// A menu label safe for the public ladder JSON and the TV menu: printable
/// characters only (no controls, no `"`), at most 64 characters, never empty.
fn menu_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && *c != '"')
        .take(64)
        .collect();
    if cleaned.trim().is_empty() {
        "Audio".to_owned()
    } else {
        cleaned
    }
}

/// The audio menu the ladder answer carries, in PMT order.
fn tracks_of(spec: &StreamSpec) -> Vec<SrtTrack> {
    spec.audio
        .iter()
        .map(|a| SrtTrack {
            name: menu_name(&a.name),
            language: a.language.clone(),
        })
        .collect()
}

/// A feed's sessions and whether the feed is closed (one lock decides both,
/// as the WebRTC feed does).
#[derive(Default)]
struct Sessions {
    list: Vec<Arc<Session>>,
    closed: bool,
}

struct Feed {
    sessions: Arc<Mutex<Sessions>>,
    done: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Counters the status and the tests read.
#[derive(Debug, Default)]
pub struct CastSrtStats {
    /// Handshakes the listen callback refused (budget, selector or panic).
    pub refused: AtomicU64,
    /// Connections admitted by the callback.
    pub admitted: AtomicU64,
    /// Attachments registered with their token.
    pub attached: AtomicU64,
    /// Authenticated connections refused after the key exchange.
    pub attach_refused: AtomicU64,
    /// Windows pushed to a feed.
    pub windows: AtomicU64,
    /// Sessions whose send failed because the write deadline had passed.
    pub write_deadline_closes: AtomicU64,
    /// Sessions whose send failed for another reason (peer gone, link broken).
    pub write_broken_closes: AtomicU64,
    /// Longest a send that hit the write deadline had run, ms.
    pub write_deadline_ms: AtomicU64,
}

impl CastSrtStats {
    /// Record why one send failed. A send the session's own `stop` ended is
    /// not a transport failure.
    fn send_failed(&self, started: Instant, deadline: Instant, stopped: bool) {
        if stopped {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            let ms = now.saturating_duration_since(started).as_millis();
            self.write_deadline_ms
                .fetch_max(u64::try_from(ms).unwrap_or(u64::MAX), Ordering::Relaxed);
            self.write_deadline_closes.fetch_add(1, Ordering::Relaxed);
        } else {
            self.write_broken_closes.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The listen callback (decision 5.7, "The listen callback, in this order"):
/// budgets first (over budget: refuse, nothing else touched), then a lookup of
/// the selector in the bounded table (no derivation for an unknown one), then
/// the passphrase for libsrt. It never writes to an entry, a token or an
/// attachment; a refusal says nothing about which step refused.
struct Gate {
    selectors: Arc<Selectors>,
    budgets: Arc<Budgets>,
    stats: Arc<CastSrtStats>,
}

impl ListenGate for Gate {
    fn admit(&self, peer: Option<SocketAddr>, stream_id: &str) -> Option<String> {
        let passphrase = if self.budgets.allow(peer) {
            multiview_control::cast_srt::selector_of(stream_id)
                .and_then(|selector| self.selectors.passphrase_for(selector))
        } else {
            None
        };
        let counter = if passphrase.is_some() {
            &self.stats.admitted
        } else {
            &self.stats.refused
        };
        counter.fetch_add(1, Ordering::Relaxed);
        passphrase
    }
}

/// Why the listener is not running, if it is not.
#[derive(Debug, Default)]
struct ListenerState {
    running: AtomicBool,
    last_error: Mutex<Option<String>>,
}

/// The cli's [`CastSrt`].
pub struct CliCastSrt {
    settings: CastSrtConfig,
    windows: Option<WindowSubscriptionSlot>,
    selectors: Arc<Selectors>,
    budgets: Arc<Budgets>,
    live: Arc<AtomicUsize>,
    feeds: Mutex<std::collections::HashMap<String, Feed>>,
    stats: Arc<CastSrtStats>,
    state: Arc<ListenerState>,
    stop: Arc<AtomicBool>,
}

impl CliCastSrt {
    /// Over the run's registry slot. `windows` resolves on use when `None`.
    #[must_use]
    pub fn new(settings: CastSrtConfig, windows: Option<WindowSubscriptionSlot>) -> Arc<Self> {
        Arc::new(Self {
            settings,
            windows,
            selectors: Arc::new(Selectors::new(SELECTOR_TTL)),
            budgets: Arc::new(Budgets::new()),
            live: Arc::new(AtomicUsize::new(0)),
            feeds: Mutex::new(std::collections::HashMap::new()),
            stats: Arc::new(CastSrtStats::default()),
            state: Arc::new(ListenerState::default()),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    /// The counters.
    #[must_use]
    pub fn stats(&self) -> Arc<CastSrtStats> {
        Arc::clone(&self.stats)
    }

    /// Whether the listener is bound now.
    #[must_use]
    pub fn running(&self) -> bool {
        self.state.running.load(Ordering::Acquire)
    }

    /// Why the listener is not running (`srt-libsrt-too-old: ...`, a bind
    /// error), or `None`.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.state
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `(overflows, dropped, written)` of every live session, and how many
    /// there are (status, chaos tests).
    #[must_use]
    pub fn session_totals(&self) -> (u64, u64, u64, usize) {
        let feeds = self.feeds();
        let (mut overflows, mut dropped, mut written, mut count) = (0, 0, 0, 0);
        for feed in feeds.values() {
            let s = feed.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            for session in &s.list {
                overflows += session.overflows.load(Ordering::Relaxed);
                dropped += session.dropped.load(Ordering::Relaxed);
                written += session.written.load(Ordering::Relaxed);
                count += 1;
            }
        }
        (overflows, dropped, written, count)
    }

    /// `(packets, bytes, age span)` of every live session's queue (tests). The
    /// span is newest minus oldest enqueue time: the age ceiling is applied at
    /// each push and pop, so it is what a queue can hold.
    #[cfg(test)]
    #[cfg_attr(not(feature = "gpl-codecs"), allow(dead_code))]
    pub(crate) fn queue_depths(&self) -> Vec<(usize, usize, Duration)> {
        let feeds = self.feeds();
        feeds
            .values()
            .flat_map(|feed| {
                let s = feed.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                s.list
                    .iter()
                    .map(|session| {
                        let q = session.lock();
                        let span = match (q.packets.front(), q.packets.back()) {
                            (Some((first, _)), Some((last, _))) => {
                                last.saturating_duration_since(*first)
                            }
                            _ => Duration::ZERO,
                        };
                        (q.packets.len(), q.bytes, span)
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Ask the listener and every feed to end.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
    }

    fn windows_slot(&self) -> Option<WindowSubscriptionSlot> {
        self.windows
            .clone()
            .or_else(crate::cast_output::installed_cast_windows)
    }

    fn feeds(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, Feed>> {
        self.feeds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Start the supervisor thread: bind `[::]:port` (refused below libsrt
    /// 1.5.7, decision 4: reported, never fatal to the run), accept until
    /// shutdown, re-bind with back-off after a socket failure.
    ///
    /// # Errors
    /// The thread could not be spawned.
    pub fn start(self: &Arc<Self>) -> std::io::Result<()> {
        let this = Arc::clone(self);
        std::thread::Builder::new()
            .name("cast-srt-listener".to_owned())
            .spawn(move || this.supervise())?;
        Ok(())
    }

    fn set_error(&self, error: Option<String>) {
        *self
            .state
            .last_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = error;
    }

    fn supervise(self: Arc<Self>) {
        let mut wait = Duration::from_secs(2);
        while !self.stop.load(Ordering::Acquire) {
            let addr = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, self.settings.port));
            let options = ListenerOptions::sender()
                .with_latency_ms(Some(self.settings.latency_ms))
                .with_bounds(SEND_BUFFER_BYTES, PEER_IDLE_MS);
            let gate = Gate {
                selectors: Arc::clone(&self.selectors),
                budgets: Arc::clone(&self.budgets),
                stats: Arc::clone(&self.stats),
            };
            match SrtListener::bind_gated(addr, &options, LISTEN_BACKLOG, KEY_LEN, Arc::new(gate)) {
                Ok(listener) => {
                    wait = Duration::from_secs(2);
                    self.set_error(None);
                    self.state.running.store(true, Ordering::Release);
                    tracing::info!(%addr, "cast srt listener ready");
                    let failure = self.accept_loop(&listener);
                    self.state.running.store(false, Ordering::Release);
                    if let Some(error) = failure {
                        tracing::warn!(%error, "cast srt listener failed");
                        self.set_error(Some(error));
                    }
                }
                Err(error) => {
                    // `srt-libsrt-too-old: ...` is the stable code (decision 4).
                    tracing::warn!(%error, "cast srt listener not started");
                    self.set_error(Some(error.to_string()));
                }
            }
            let until = Instant::now() + wait;
            while Instant::now() < until && !self.stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(100));
            }
            wait = (wait * 2).min(Duration::from_secs(60));
        }
    }

    /// Accept until stop (`None`) or the socket fails (`Some`).
    fn accept_loop(&self, listener: &SrtListener) -> Option<String> {
        loop {
            let stop = Arc::clone(&self.stop);
            let accepted = listener.accept(&move || stop.load(Ordering::Acquire));
            match accepted {
                Ok((socket, _peer)) => self.admit_connection(socket),
                Err(multiview_srt_sys::SrtError::Interrupted) => return None,
                Err(e) => return Some(e.to_string()),
            }
        }
    }

    /// An authenticated connection: the key exchange succeeded (libsrt only
    /// returns such a socket with enforced encryption), the stream id names a
    /// pending selector, the token is still live at the same generation.
    fn admit_connection(&self, socket: SrtSocket) {
        let refuse = |why: &str| {
            self.stats.attach_refused.fetch_add(1, Ordering::Relaxed);
            tracing::info!(why, "cast srt connection refused after the handshake");
        };
        if self.live.load(Ordering::Acquire) >= MAX_SRT_CONNECTIONS {
            return refuse("cap");
        }
        if !socket.key_secured() {
            return refuse("key");
        }
        let Some(selector) = socket
            .stream_id()
            .ok()
            .and_then(|sid| multiview_control::cast_srt::selector_of(&sid).map(str::to_owned))
        else {
            return refuse("stream id");
        };
        let Some(redeemed) = self.selectors.redeem(&selector) else {
            return refuse("selector");
        };
        // From here the selector is consumed: a refusal is a failed connect
        // attempt of its output (decision 4.6).
        let failed = |why: &str| {
            self.selectors.record_failure(&redeemed.config_id);
            redeemed.attachment.fence();
            refuse(why);
        };
        if !(redeemed.register)(&redeemed.attachment) {
            return failed("registrar");
        }
        let Ok(spec_binding) = self.binding_of(&redeemed.config_id) else {
            return failed("output");
        };
        let Some(spec) = spec_of(&spec_binding) else {
            return failed("layout");
        };
        let session = Session::with_audio(Arc::clone(&redeemed.attachment), spec.audio.len());
        {
            let weak = Arc::downgrade(&session);
            redeemed.attachment.set_closer(Box::new(move || {
                if let Some(session) = weak.upgrade() {
                    session.close();
                }
            }));
        }
        if !self.join_feed(&redeemed.config_id, &session) {
            return failed("feed");
        }
        self.live.fetch_add(1, Ordering::AcqRel);
        self.stats.attached.fetch_add(1, Ordering::Relaxed);
        let live = Arc::clone(&self.live);
        let writer_session = Arc::clone(&session);
        let stats = Arc::clone(&self.stats);
        let spawned = std::thread::Builder::new()
            .name("cast-srt-writer".to_owned())
            .spawn(move || {
                // The slot is released on every exit, a panic included.
                let _slot = SlotGuard(live);
                let _close = SessionCloseGuard(Arc::clone(&writer_session));
                writer_main(&writer_session, socket, &spec, stats);
            });
        if spawned.is_err() {
            self.selectors.record_failure(&redeemed.config_id);
            session.close();
            session.attachment.fence();
            self.live.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn binding_of(&self, config_id: &str) -> Result<EffectiveBinding, ()> {
        let factory = self.windows_slot().and_then(|s| s.load()).ok_or(())?;
        factory
            .resolve(&multiview_control::WhepScope::Output(config_id.to_owned()))
            .map_err(|_| ())
    }

    /// Add `session` to the live feed of `config_id`, starting it if needed.
    fn join_feed(&self, config_id: &str, session: &Arc<Session>) -> bool {
        for _ in 0..2 {
            let mut feeds = self.feeds();
            feeds.retain(|_, f| !f.done.load(Ordering::Acquire));
            if let Some(feed) = feeds.get(config_id) {
                let mut sessions = feed.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                if !sessions.closed {
                    sessions.list.push(Arc::clone(session));
                    return true;
                }
            }
            feeds.remove(config_id);
            match self.start_feed(config_id) {
                Some(feed) => {
                    feeds.insert(config_id.to_owned(), feed);
                }
                None => return false,
            }
        }
        false
    }

    fn start_feed(&self, config_id: &str) -> Option<Feed> {
        let factory = self.windows_slot().and_then(|s| s.load())?;
        let scope = multiview_control::WhepScope::Output(config_id.to_owned());
        let binding = factory.resolve(&scope).ok()?;
        let subscription = factory.subscribe(&scope, binding.config_generation).ok()?;
        let sessions = Arc::new(Mutex::new(Sessions::default()));
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = FeedWorker::new(
            &binding,
            subscription,
            Arc::clone(&sessions),
            Arc::clone(&self.stats),
        );
        let (thread_stop, thread_done) = (Arc::clone(&stop), Arc::clone(&done));
        std::thread::Builder::new()
            .name("cast-srt-feed".to_owned())
            .spawn(move || {
                worker.run(&thread_stop);
                thread_done.store(true, Ordering::Release);
            })
            .ok()?;
        Some(Feed {
            sessions,
            done,
            stop,
        })
    }
}

impl CastSrt for CliCastSrt {
    fn connect_failures(&self, config_id: &str) -> u64 {
        self.selectors.connect_failures(config_id)
    }

    fn available(&self, config_id: &str) -> bool {
        self.running()
            && self.selectors.len() + self.live.load(Ordering::Acquire) < MAX_SRT_CONNECTIONS
            && self
                .binding_of(config_id)
                .is_ok_and(|b| spec_of(&b).is_some())
    }

    fn issue(
        &self,
        config_id: &str,
        token: &str,
        attachment: Arc<CastAttachment>,
        register: Registrar,
    ) -> Option<SrtOffer> {
        if !self.available(config_id) {
            return None;
        }
        let tracks = self
            .binding_of(config_id)
            .ok()
            .and_then(|b| spec_of(&b))
            .map(|spec| tracks_of(&spec))?;
        let selector = self.selectors.issue(
            token,
            &attachment.stream_id.clone(),
            config_id,
            register,
            attachment,
            self.live.load(Ordering::Acquire),
        )?;
        Some(SrtOffer {
            tracks,
            host: self.settings.host.clone(),
            port: self.settings.port,
            latency_ms: self.settings.latency_ms,
            sid: selector,
            expires_in_ms: u64::try_from(SELECTOR_TTL.as_millis()).unwrap_or(30_000),
        })
    }
}

/// One session's writer: header, then packets until the queue closes or a
/// write fails. Every send runs under the muxer's operation-wide deadline.
fn writer_main(
    session: &Arc<Session>,
    socket: SrtSocket,
    spec: &StreamSpec,
    stats: Arc<CastSrtStats>,
) {
    let stop = Arc::clone(&session.stop);
    let stopped = Arc::clone(&session.stop);
    let writer: multiview_ffmpeg::PacketWriter = Box::new(
        move |data: &[u8], budget: &multiview_ffmpeg::IoBudget<'_>| {
            let started = Instant::now();
            let deadline = budget.deadline().unwrap_or(started + WRITE_DEADLINE);
            let sent = socket
                .send(data, deadline, &|| budget.should_stop())
                .is_ok();
            if !sent {
                stats.send_failed(started, deadline, stopped.load(Ordering::Acquire));
            }
            sent
        },
    );
    let muxer = Muxer::create_with_writer("mpegts", LIVE_PAYLOAD, stop, writer);
    let mut muxer = match muxer {
        Ok(muxer) => muxer,
        Err(error) => {
            tracing::warn!(%error, stream = %session.attachment.stream_id, "cast srt session: muxer not created");
            return;
        }
    };
    let result = write_session(&mut muxer, session, spec);
    let written = session.written.load(Ordering::Relaxed);
    if let Err(error) = result {
        tracing::warn!(
            %error, written, stream = %session.attachment.stream_id,
            "cast srt session ended on a write error"
        );
    } else {
        tracing::info!(
            written, stream = %session.attachment.stream_id,
            "cast srt session closed"
        );
    }
}

fn write_session(
    muxer: &mut Muxer,
    session: &Session,
    spec: &StreamSpec,
) -> Result<(), multiview_ffmpeg::FfmpegError> {
    let video = muxer.add_stream_from_parameters(&spec.video.0, spec.video.1)?;
    // Stream order is PMT order: the program mix first, then the tracks.
    let mut audio: Vec<(StreamKind, usize)> = Vec::with_capacity(spec.audio.len());
    for a in &spec.audio {
        let index = muxer.add_stream_from_parameters(&a.params, a.time_base)?;
        if let Some(language) = &a.language {
            muxer.set_stream_metadata(index, "language", language)?;
        }
        audio.push((a.kind, index));
    }
    muxer.arm_io_deadline(Some(WRITE_DEADLINE));
    muxer.write_header()?;
    while let Some(packet) = session.pop() {
        let index = match packet.kind() {
            StreamKind::Video => video,
            kind => match audio.iter().find(|(k, _)| *k == kind) {
                Some((_, i)) => *i,
                None => continue,
            },
        };
        muxer.arm_io_deadline(Some(WRITE_DEADLINE));
        muxer.write_packet(index, packet.into_owned_packet())?;
        // One TS packet group per access unit: nothing waits in libav's buffers.
        muxer.flush()?;
        session.written.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

/// Releases one live-connection slot on drop (also while unwinding).
struct SlotGuard(Arc<AtomicUsize>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Fences and closes a session on drop (also while unwinding), so a writer panic leaves no orphan session.
struct SessionCloseGuard(Arc<Session>);

impl Drop for SessionCloseGuard {
    fn drop(&mut self) {
        self.0.attachment.fence();
        self.0.close();
    }
}

/// The off-clock thread of one cast output's SRT feed.
struct FeedWorker {
    subscription: Subscription,
    sessions: Arc<Mutex<Sessions>>,
    stats: Arc<CastSrtStats>,
    video: Rational,
    cadence: Rational,
    audio: Vec<(StreamKind, Component, Rational, i64)>,
    held: Option<crate::output_window_registry::SubscriptionWindow>,
}

impl FeedWorker {
    fn new(
        binding: &EffectiveBinding,
        subscription: Subscription,
        sessions: Arc<Mutex<Sessions>>,
        stats: Arc<CastSrtStats>,
    ) -> Self {
        Self {
            subscription,
            sessions,
            stats,
            video: binding.video.time_base,
            cadence: binding.video.cadence,
            audio: spec_of(binding)
                .map(|spec| {
                    spec.audio
                        .into_iter()
                        .map(|a| (a.kind, a.component, a.time_base, a.span))
                        .collect()
                })
                .unwrap_or_default(),
            held: None,
        }
    }

    fn run(mut self, stop: &AtomicBool) {
        let mut idle_since: Option<Instant> = None;
        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let idle = {
                let mut s = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                s.list.retain(|v| !v.is_dead());
                s.list.is_empty()
            };
            if !idle {
                idle_since = None;
            } else if idle_since.get_or_insert_with(Instant::now).elapsed() >= FEED_LINGER {
                let mut s = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
                s.list.retain(|v| !v.is_dead());
                if s.list.is_empty() {
                    s.closed = true;
                    break;
                }
                idle_since = None;
            }
            let next = match self.held.take() {
                Some(window) => Ok(Some(window)),
                None => self.subscription.try_recv_window(),
            };
            match next {
                Ok(Some(window)) => {
                    if !self.publish(&window) {
                        self.held = Some(window);
                        std::thread::park_timeout(FEED_PARK);
                    }
                }
                Ok(None) => std::thread::park_timeout(FEED_PARK),
                Err(_) => break,
            }
        }
        self.held = None;
        let sessions = {
            let mut s = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            s.closed = true;
            std::mem::take(&mut s.list)
        };
        for session in sessions {
            session.attachment.fence();
            session.close();
        }
    }

    /// The `(component, tick)` of every packet; `None`: a packet has none.
    fn ticks(&self, packets: &[EncodedPacket]) -> Option<Vec<(Component, u64)>> {
        let mut out = Vec::with_capacity(packets.len() + 4);
        for packet in packets {
            let pts = packet.pts()?;
            match packet.kind() {
                StreamKind::Video => {
                    out.push((Component::Video, tick_of(pts, self.video, self.cadence)?));
                }
                kind => {
                    let Some((_, component, base, span)) =
                        self.audio.iter().find(|(k, _, _, _)| *k == kind)
                    else {
                        // Not an audio stream of this program: the writer skips it.
                        continue;
                    };
                    let first = tick_of(pts, *base, self.cadence)?;
                    let last = tick_of(pts.checked_add(*span - 1)?, *base, self.cadence)?;
                    if last < first || last - first > 64 {
                        return None;
                    }
                    out.extend((first..=last).map(|t| (component.clone(), t)));
                }
            }
        }
        Some(out)
    }

    /// Judge `window` for every session (decision 5.4), then push its packets
    /// to the sessions that passed. `false`: a gate holds it (not labelled
    /// yet): try again.
    fn publish(&mut self, window: &crate::output_window_registry::SubscriptionWindow) -> bool {
        let packets = window.permit.packets();
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .clone();
        let Some(ticks) = self.ticks(packets) else {
            tracing::warn!(
                packets = packets.len(),
                sessions = sessions.len(),
                "cast srt feed: a window has a packet without a usable timestamp; attachments fenced"
            );
            for s in &sessions {
                s.attachment.fence();
            }
            return true;
        };
        let mut passed = Vec::with_capacity(sessions.len());
        for s in &sessions {
            if s.attachment.is_fenced() {
                continue;
            }
            match s
                .attachment
                .admit_window(ticks.iter().map(|(c, t)| (c, *t)))
            {
                Ok(()) => passed.push(Arc::clone(s)),
                Err(GateRefusal::NotYet) => return false,
                Err(GateRefusal::Fenced) => {
                    let why = refusal_detail(&s.attachment, &ticks);
                    tracing::warn!(
                        stream = %s.attachment.stream_id,
                        %why,
                        "cast srt feed: the identity gate refused a window; attachment fenced"
                    );
                }
            }
        }
        if passed.is_empty() {
            return true;
        }
        self.stats.windows.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        for packet in packets {
            if packet.kind() != StreamKind::Video
                && !self.audio.iter().any(|(k, _, _, _)| *k == packet.kind())
            {
                // Not carried by this program: never queued.
                continue;
            }
            for s in &passed {
                s.push(packet, now);
            }
        }
        true
    }
}

/// The first `(component, tick)` the gate cannot clear for `attachment`, as a
/// bounded log string (component name, tick, label state; never a token).
fn refusal_detail(attachment: &CastAttachment, ticks: &[(Component, u64)]) -> String {
    let lists = attachment.labels().lists();
    let clearance = attachment.clearance();
    for (component, tick) in ticks {
        match lists.get(component).and_then(|l| l.resolve(*tick)) {
            None => {
                return format!(
                    "{component:?} tick {tick}: no label (labelled components {})",
                    lists.len()
                );
            }
            Some(id) if !clearance.clears(component, id) => {
                return format!(
                    "{component:?} tick {tick}: label not in the attachment's clearance"
                );
            }
            Some(_) => {}
        }
    }
    "fenced concurrently".to_owned()
}

/// The output tick a timestamp `pts` in `base` lies in.
fn tick_of(pts: i64, base: Rational, cadence: Rational) -> Option<u64> {
    let num = i128::from(pts)
        .checked_mul(i128::from(base.num))?
        .checked_mul(i128::from(cadence.num))?;
    let den = i128::from(base.den).checked_mul(i128::from(cadence.den))?;
    if den <= 0 {
        return None;
    }
    u64::try_from(num.div_euclid(den)).ok()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod name_tests {
    #[test]
    fn slot_guard_releases_the_slot_on_panic() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let live = Arc::new(AtomicUsize::new(1));
        let held = Arc::clone(&live);
        let joined = std::thread::spawn(move || {
            let _slot = super::SlotGuard(held);
            std::panic::panic_any("writer unwind");
        })
        .join();
        assert!(joined.is_err(), "the thread panicked");
        assert_eq!(
            live.load(Ordering::Acquire),
            0,
            "slot released while unwinding"
        );
    }

    #[test]
    fn menu_names_are_bounded_and_printable() {
        assert_eq!(super::menu_name("a\u{7}\"b"), "ab");
        assert_eq!(super::menu_name(&"x".repeat(500)).len(), 64);
        assert_eq!(super::menu_name("\n"), "Audio");
    }
}
