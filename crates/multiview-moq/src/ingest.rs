//! `MoQ` **ingest**: an app publishes a camera/mic broadcast to the engine.
//!
//! Design: `docs/architecture/moq-ingest.md` (R3). This module is the
//! transport half and does not depend on ffmpeg. It holds:
//!
//! * [`IngestHub`]: per-source leases with short-lived single-use tickets, one
//!   live session per source, replacement by the same publisher identity,
//!   `409` for another identity, and revocation that ends the **live** session.
//! * [`IngestHub::serve`]: one accepted WebTransport session. It runs the
//!   moq-net SETUP and admits only the broadcast named the source id. It
//!   validates the hang catalog against the grant and the
//!   [`IngestLimits`], then reads frames into a bounded [`IngestRing`].
//! * [`IngestRing`]: the only hand-off to the decoder. `try_push` drops the
//!   oldest unit and never waits; the decoder polls it from its own thread.
//!   Neither side ever waits on the other, and the output clock never reads
//!   it (invariants #1/#10).
//!
//! The ticket is a secret. It is stored only as a SHA-256 digest, is never
//! logged, and every `Debug` impl here redacts it.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

/// The ingest policy limits. Every value is a **policy** choice (see the design
/// note), except where marked as a library limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngestLimits {
    /// Largest accepted long side (SPS / catalog), in pixels.
    pub max_width: u32,
    /// Largest accepted short side, in pixels (1088 = 1080p's macroblock-aligned height).
    pub max_height: u32,
    /// Highest accepted frame rate (catalog `framerate`, and the measured rate).
    pub max_fps: u32,
    /// Largest accepted video access unit, in bytes.
    pub max_video_frame: usize,
    /// Largest accepted audio frame, in bytes.
    pub max_audio_frame: usize,
    /// Largest accepted catalog, in bytes.
    pub max_catalog: usize,
}

impl IngestLimits {
    /// Whether a `w`×`h` coded picture is within the cap in either orientation
    /// (a portrait 1080×1920 is the landscape 1920×1080 held upright).
    #[must_use]
    pub const fn allows_size(&self, w: u32, h: u32) -> bool {
        let (long, short) = if w >= h { (w, h) } else { (h, w) };
        long <= self.max_width && short <= self.max_height
    }
}

/// The default ingest policy: up to 1920×1088 at 60 fps (`MAX_INGEST_*`).
pub const DEFAULT_LIMITS: IngestLimits = IngestLimits {
    max_width: MAX_INGEST_WIDTH,
    max_height: MAX_INGEST_HEIGHT,
    max_fps: MAX_INGEST_FPS,
    max_video_frame: 2 * 1024 * 1024,
    max_audio_frame: 16 * 1024,
    max_catalog: 64 * 1024,
};

/// Policy: the widest coded picture an ingest accepts. Software libav H.264
/// decode budget, not a protocol limit.
pub const MAX_INGEST_WIDTH: u32 = 1920;
/// Policy: the tallest coded picture (1080 rounded up to whole macroblocks).
pub const MAX_INGEST_HEIGHT: u32 = 1088;
/// Policy: the highest accepted frame rate.
pub const MAX_INGEST_FPS: u32 = 60;

/// How long a minted ticket stays claimable.
pub const TICKET_TTL: Duration = Duration::from_secs(30);
/// Unclaimed tickets per source (a publisher that POSTs in a loop sheds).
pub const MAX_TICKETS_PER_SOURCE: usize = 4;
/// Live ingest sessions across every source.
pub const MAX_INGEST_SESSIONS: usize = 16;
/// The moq-net SETUP + announce + catalog must complete within this.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an ended lease's status stays readable.
pub const ENDED_RETENTION: Duration = Duration::from_secs(60);
/// A unit decoded within this window counts as "receiving".
pub const RECEIVING_WINDOW: Duration = Duration::from_secs(2);
/// A forward jump bigger than this (or any step backwards) is a discontinuity.
pub const DISCONTINUITY_JUMP_US: u64 = 5_000_000;

/// Ring bounds: units and bytes, drop-oldest.
pub const RING_VIDEO_UNITS: usize = 64;
/// Audio units held (≈2.5 s of 20 ms Opus).
pub const RING_AUDIO_UNITS: usize = 128;
/// Total bytes held across both kinds.
pub const RING_BYTES: usize = 8 * 1024 * 1024;

/// MoQ application close codes, the same values as their HTTP status (moq-net
/// offsets app codes past its reserved range on the wire).
pub mod close_code {
    /// Revoked by the operator or account (or the lease was DELETEd).
    pub const REVOKED: u16 = 403;
    /// The session's authorization expired.
    pub const EXPIRED: u16 = 408;
    /// Another session of the same publisher replaced this one.
    pub const TAKEN_OVER: u16 = 409;
    /// The publish violates policy (namespace, grant, codec, size, rate).
    pub const REFUSED: u16 = 422;
}

/// Why a session ended (the lease status `end_reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The publisher closed the session or the transport dropped.
    Closed,
    /// A newer session of the same publisher identity replaced it.
    TakenOver,
    /// Revoked: lease DELETE, account revoke, or an operator action.
    Revoked,
    /// The lease's `expires_at` passed.
    Expired,
    /// A policy refusal ([`Refusal`]).
    Refused(Refusal),
    /// The engine shut down.
    Shutdown,
}

impl EndReason {
    /// The stable wire name (`end_reason` in the status JSON).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::TakenOver => "taken_over",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
            Self::Refused(_) => "refused",
            Self::Shutdown => "shutdown",
        }
    }

    fn close_code(self) -> Option<u16> {
        match self {
            Self::Closed | Self::Shutdown => None,
            Self::TakenOver => Some(close_code::TAKEN_OVER),
            Self::Revoked => Some(close_code::REVOKED),
            Self::Expired => Some(close_code::EXPIRED),
            Self::Refused(_) => Some(close_code::REFUSED),
        }
    }
}

/// A policy refusal of a publish, with a stable name the app can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A broadcast other than the source id was announced.
    WrongNamespace,
    /// A rendition of a kind the lease does not grant.
    UngrantedTrack,
    /// No supported codec / container, or more than one rendition of a kind.
    UnsupportedCodec,
    /// The catalog is missing, unparseable, or over its size cap.
    BadCatalog,
    /// A frame over its size cap.
    FrameTooLarge,
    /// A picture over [`MAX_INGEST_WIDTH`]×[`MAX_INGEST_HEIGHT`].
    ResolutionTooHigh,
    /// A frame rate over [`MAX_INGEST_FPS`].
    FrameRateTooHigh,
}

impl Refusal {
    /// The stable wire name (`refusal` in the status JSON).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WrongNamespace => "wrong_namespace",
            Self::UngrantedTrack => "ungranted_track",
            Self::UnsupportedCodec => "unsupported_codec",
            Self::BadCatalog => "bad_catalog",
            Self::FrameTooLarge => "frame_too_large",
            Self::ResolutionTooHigh => "resolution_too_high",
            Self::FrameRateTooHigh => "frame_rate_too_high",
        }
    }
}

/// What a lease grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grants {
    /// May publish one video rendition.
    pub camera: bool,
    /// May publish one audio rendition.
    pub mic: bool,
}

/// A lease request the control plane has already authorized.
#[derive(Clone)]
pub struct LeaseRequest {
    /// Publisher identity: a new lease from the same identity replaces its own
    /// live session, and a different one is `409` while a session is live.
    pub identity: String,
    /// What the credential grants.
    pub grants: Grants,
    /// The session cut-off.
    pub expires_at: SystemTime,
    /// Account engine-session id, when the credential was one (for `bind_session`).
    pub grant_id: Option<String>,
}

impl std::fmt::Debug for LeaseRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseRequest")
            .field("grants", &self.grants)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// A minted lease. Holds the ticket secret; `Debug` redacts it.
pub struct IssuedLease {
    /// Lease identifier.
    pub lease_id: String,
    /// Per-source generation (monotonic).
    pub generation: u64,
    /// The single-use ticket (secret; goes only into the response `url`).
    pub ticket: String,
    /// Granted kinds.
    pub grants: Grants,
    /// Session cut-off.
    pub expires_at: SystemTime,
}

impl std::fmt::Debug for IssuedLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedLease")
            .field("lease_id", &self.lease_id)
            .field("generation", &self.generation)
            .field("ticket", &"<redacted>")
            .field("grants", &self.grants)
            .finish_non_exhaustive()
    }
}

/// Why a lease cannot be minted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseReject {
    /// Not a configured `moq` source.
    NotFound,
    /// A different publisher identity holds a live session.
    Conflict,
    /// Too many unclaimed tickets or live sessions.
    Capacity,
    /// The expiry is already past or nothing is granted.
    Forbidden,
}

/// Why a CONNECT ticket is refused (before any session exists).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestClaimReject {
    /// No ticket, a `token=` query, or an unknown/used/expired ticket.
    Unauthorized,
    /// The ticket belongs to another source path.
    Forbidden,
    /// A different publisher took the source since the lease was minted.
    Conflict,
    /// The global session cap.
    Capacity,
}

/// A source's ingest policy (from config).
#[derive(Clone, Default)]
pub struct SourcePolicy {
    /// Accept an audio rendition at all.
    pub audio: bool,
}

/// The lease state (status JSON `state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseState {
    /// Minted, ticket not yet claimed.
    Waiting,
    /// Session up, nothing decoded recently.
    Connected,
    /// Media decoded within [`RECEIVING_WINDOW`].
    Receiving,
    /// Session over (see `end_reason`).
    Ended,
}

impl LeaseState {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Connected => "connected",
            Self::Receiving => "receiving",
            Self::Ended => "ended",
        }
    }
}

/// A snapshot of one lease's status (`GET …/moq-publish/{lease_id}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseStatus {
    /// Lease identifier.
    pub lease_id: String,
    /// Generation.
    pub generation: u64,
    /// State.
    pub state: LeaseState,
    /// Video decoded within the receiving window.
    pub video: bool,
    /// Audio decoded within the receiving window.
    pub audio: bool,
    /// At least one keyframe decoded this session.
    pub decoded_keyframe: bool,
    /// Units the ring dropped (oldest-first) this session.
    pub dropped_units: u64,
    /// Milliseconds since the last decoded unit, if any.
    pub last_media_ms_ago: Option<u64>,
    /// Why it ended.
    pub end_reason: Option<EndReason>,
}

/// Decoder-side liveness the status reads. Shared, lock-free.
#[derive(Debug)]
pub struct IngestStatus {
    origin: Instant,
    connected: AtomicBool,
    video_at_ms: AtomicU64,
    audio_at_ms: AtomicU64,
    keyframe: AtomicBool,
}

impl IngestStatus {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            connected: AtomicBool::new(false),
            video_at_ms: AtomicU64::new(0),
            audio_at_ms: AtomicU64::new(0),
            keyframe: AtomicBool::new(false),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    }

    /// The decoder produced a picture (`keyframe`: it came from an IDR).
    pub fn mark_video_decoded(&self, keyframe: bool) {
        self.video_at_ms.store(self.now_ms(), Ordering::Release);
        if keyframe {
            self.keyframe.store(true, Ordering::Release);
        }
    }

    /// The decoder produced audio.
    pub fn mark_audio_decoded(&self) {
        self.audio_at_ms.store(self.now_ms(), Ordering::Release);
    }

    fn recent(&self, at: &AtomicU64) -> (bool, Option<u64>) {
        let at = at.load(Ordering::Acquire);
        if at == 0 {
            return (false, None);
        }
        let ago = self.now_ms().saturating_sub(at);
        (u128::from(ago) <= RECEIVING_WINDOW.as_millis(), Some(ago))
    }
}

/// The kind of an [`IngestUnit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitKind {
    /// One H.264 access unit.
    Video,
    /// One audio frame.
    Audio,
}

/// One demuxed unit on its way to the decoder.
#[derive(Clone)]
pub struct IngestUnit {
    /// Video or audio.
    pub kind: UnitKind,
    /// The payload (Annex-B or AVCC for video; a raw AU for audio).
    pub data: Bytes,
    /// The publisher's media timestamp, in microseconds.
    pub pts_us: u64,
    /// The AU holds an IDR slice (video only).
    pub keyframe: bool,
    /// A gap precedes this unit (ring drop, timestamp jump, new session):
    /// the decoder re-anchors timing and, for video, waits for a keyframe.
    pub discontinuity: bool,
}

impl std::fmt::Debug for IngestUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestUnit")
            .field("kind", &self.kind)
            .field("len", &self.data.len())
            .field("pts_us", &self.pts_us)
            .field("keyframe", &self.keyframe)
            .field("discontinuity", &self.discontinuity)
            .finish()
    }
}

#[derive(Default)]
struct RingInner {
    video: VecDeque<IngestUnit>,
    audio: VecDeque<IngestUnit>,
    bytes: usize,
    video_gap: bool,
    audio_gap: bool,
}

/// The bounded, drop-oldest hand-off between the network reader and the decoder.
///
/// Both sides hold the lock for O(1) work and never across I/O. A full ring
/// drops its oldest unit of the same kind (then the oldest of the other kind
/// if the byte cap still binds) and flags a discontinuity on what remains.
#[derive(Debug)]
pub struct IngestRing {
    inner: Mutex<RingInner>,
    closed: AtomicBool,
    dropped: AtomicU64,
    video_cap: usize,
    audio_cap: usize,
    byte_cap: usize,
}

impl std::fmt::Debug for RingInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RingInner")
            .field("video", &self.video.len())
            .field("audio", &self.audio.len())
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl Default for IngestRing {
    fn default() -> Self {
        Self::with_caps(RING_VIDEO_UNITS, RING_AUDIO_UNITS, RING_BYTES)
    }
}

impl IngestRing {
    /// A ring with explicit bounds (tests use small ones).
    #[must_use]
    pub fn with_caps(video: usize, audio: usize, bytes: usize) -> Self {
        Self {
            inner: Mutex::new(RingInner::default()),
            closed: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
            video_cap: video.max(1),
            audio_cap: audio.max(1),
            byte_cap: bytes.max(1),
        }
    }

    /// Offer a unit without waiting. A unit larger than the byte cap is
    /// dropped by itself. Returns `false` if the ring is closed.
    pub fn try_push(&self, unit: IngestUnit) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        if unit.data.len() > self.byte_cap {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            match unit.kind {
                UnitKind::Video => inner.video_gap = true,
                UnitKind::Audio => inner.audio_gap = true,
            }
            return true;
        }
        let mut dropped = 0u64;
        let (cap, kind) = (
            match unit.kind {
                UnitKind::Video => self.video_cap,
                UnitKind::Audio => self.audio_cap,
            },
            unit.kind,
        );
        while queue(&mut inner, kind).len() >= cap {
            if let Some(old) = queue(&mut inner, kind).pop_front() {
                inner.bytes -= old.data.len();
                dropped += 1;
                set_gap(&mut inner, kind);
            }
        }
        while inner.bytes + unit.data.len() > self.byte_cap {
            // Shed the oldest bytes: video first (it is the heavy kind).
            let victim = if inner.video.is_empty() {
                UnitKind::Audio
            } else {
                UnitKind::Video
            };
            let Some(old) = queue(&mut inner, victim).pop_front() else {
                break;
            };
            inner.bytes -= old.data.len();
            dropped += 1;
            set_gap(&mut inner, victim);
        }
        inner.bytes += unit.data.len();
        let mut unit = unit;
        let gap = match kind {
            UnitKind::Video => std::mem::take(&mut inner.video_gap),
            UnitKind::Audio => std::mem::take(&mut inner.audio_gap),
        };
        unit.discontinuity |= gap;
        queue(&mut inner, kind).push_back(unit);
        if dropped > 0 {
            self.dropped.fetch_add(dropped, Ordering::Relaxed);
        }
        true
    }

    /// Take the oldest unit (video and audio interleaved by timestamp), if any.
    pub fn pop(&self) -> Option<IngestUnit> {
        let mut inner = self.inner.lock().ok()?;
        let kind = match (inner.video.front(), inner.audio.front()) {
            (Some(v), Some(a)) => {
                if v.pts_us <= a.pts_us {
                    UnitKind::Video
                } else {
                    UnitKind::Audio
                }
            }
            (Some(_), None) => UnitKind::Video,
            (None, Some(_)) => UnitKind::Audio,
            (None, None) => return None,
        };
        let unit = queue(&mut inner, kind).pop_front()?;
        inner.bytes -= unit.data.len();
        Some(unit)
    }

    /// Mark the ring closed: the publisher is gone. Pending units stay poppable.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Closed and drained.
    #[must_use]
    pub fn is_ended(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            && self
                .inner
                .lock()
                .map(|i| i.video.is_empty() && i.audio.is_empty())
                .unwrap_or(true)
    }

    /// Units dropped so far.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Bytes currently held (bounded by the byte cap).
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.inner.lock().map(|i| i.bytes).unwrap_or(0)
    }
}

fn queue(inner: &mut RingInner, kind: UnitKind) -> &mut VecDeque<IngestUnit> {
    match kind {
        UnitKind::Video => &mut inner.video,
        UnitKind::Audio => &mut inner.audio,
    }
}

fn set_gap(inner: &mut RingInner, kind: UnitKind) {
    match kind {
        UnitKind::Video => inner.video_gap = true,
        UnitKind::Audio => inner.audio_gap = true,
    }
}

/// The accepted video rendition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrack {
    /// The track name in the broadcast.
    pub name: String,
    /// `true` for `avc3` (Annex-B, parameter sets inline).
    pub inline: bool,
    /// The avcC record (`avc1`) from the catalog `description`.
    pub description: Option<Bytes>,
    /// Catalog coded size, if declared.
    pub coded: Option<(u32, u32)>,
    /// Clockwise quarter turns (0..=3) to show the picture upright (catalog
    /// `video.rotation`); the engine rotates before fitting.
    pub quarter_turns: u8,
    /// Mirror horizontally after rotating (catalog `video.flip`).
    pub flip: bool,
}

/// The accepted audio codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioCodec {
    /// Opus at 48 kHz.
    Opus,
    /// AAC-LC with its `AudioSpecificConfig`.
    Aac {
        /// The ASC bytes.
        asc: Bytes,
    },
}

/// The accepted audio rendition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrack {
    /// The track name in the broadcast.
    pub name: String,
    /// Codec.
    pub codec: AudioCodec,
    /// Sample rate (48000).
    pub sample_rate: u32,
    /// Channels (1 or 2).
    pub channels: u16,
}

/// What a session's catalog resolved to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tracks {
    /// The video rendition, if any.
    pub video: Option<VideoTrack>,
    /// The audio rendition, if any.
    pub audio: Option<AudioTrack>,
}

/// Resolve a hang catalog against the grant and limits.
///
/// # Errors
/// A [`Refusal`] naming the violated policy.
pub fn select_tracks(
    catalog: &[u8],
    grants: Grants,
    limits: &IngestLimits,
) -> Result<Tracks, Refusal> {
    use hang::catalog::{AudioCodec as HAudio, Container, VideoCodec as HVideo};
    if catalog.len() > limits.max_catalog {
        return Err(Refusal::BadCatalog);
    }
    let parsed: hang::catalog::Catalog<()> =
        hang::catalog::Catalog::from_slice(catalog).map_err(|_| Refusal::BadCatalog)?;
    let videos = &parsed.video.renditions;
    let audios = &parsed.audio.renditions;
    if videos.len() > 1 || audios.len() > 1 {
        return Err(Refusal::UnsupportedCodec);
    }
    if (!videos.is_empty() && !grants.camera) || (!audios.is_empty() && !grants.mic) {
        return Err(Refusal::UngrantedTrack);
    }
    let quarter_turns = match parsed.video.rotation {
        None => 0,
        Some(deg) => {
            let turns = deg / 90.0;
            if !deg.is_finite() || (turns - turns.round()).abs() > f64::EPSILON {
                return Err(Refusal::UnsupportedCodec);
            }
            #[allow(clippy::cast_possible_truncation)]
            // reason: a finite whole number of turns, reduced mod 4.
            let turns = (turns.round() as i64).rem_euclid(4);
            u8::try_from(turns).unwrap_or(0)
        }
    };
    let mut tracks = Tracks::default();
    if let Some((name, config)) = videos.iter().next() {
        if !matches!(config.container, Container::Legacy) {
            return Err(Refusal::UnsupportedCodec);
        }
        let HVideo::H264(h264) = &config.codec else {
            return Err(Refusal::UnsupportedCodec);
        };
        if !h264.inline && config.description.is_none() {
            return Err(Refusal::UnsupportedCodec);
        }
        let coded = config.coded_width.zip(config.coded_height);
        if let Some((w, h)) = coded
            && !limits.allows_size(w, h)
        {
            return Err(Refusal::ResolutionTooHigh);
        }
        if config
            .framerate
            .is_some_and(|fps| fps > f64::from(limits.max_fps) + 0.5)
        {
            return Err(Refusal::FrameRateTooHigh);
        }
        tracks.video = Some(VideoTrack {
            name: name.clone(),
            inline: h264.inline,
            description: config.description.clone(),
            coded,
            quarter_turns,
            flip: parsed.video.flip.unwrap_or(false),
        });
    }
    if let Some((name, config)) = audios.iter().next() {
        if !matches!(config.container, Container::Legacy) || config.sample_rate != 48_000 {
            return Err(Refusal::UnsupportedCodec);
        }
        let channels = u16::try_from(config.channel_count).unwrap_or(0);
        if !(1..=2).contains(&channels) {
            return Err(Refusal::UnsupportedCodec);
        }
        let codec = match &config.codec {
            HAudio::Opus => AudioCodec::Opus,
            HAudio::AAC(aac) if aac.profile == 2 => AudioCodec::Aac {
                asc: config
                    .description
                    .clone()
                    .ok_or(Refusal::UnsupportedCodec)?,
            },
            _ => return Err(Refusal::UnsupportedCodec),
        };
        tracks.audio = Some(AudioTrack {
            name: name.clone(),
            codec,
            sample_rate: config.sample_rate,
            channels,
        });
    }
    if tracks.video.is_none() && tracks.audio.is_none() {
        return Err(Refusal::UnsupportedCodec);
    }
    Ok(tracks)
}

/// Whether an H.264 AU (Annex-B when `annexb`, else 4-byte length-prefixed)
/// holds an IDR slice.
#[must_use]
pub fn au_is_idr(payload: &[u8], annexb: bool) -> bool {
    if annexb {
        let mut i = 0;
        while i + 3 < payload.len() {
            if payload[i] == 0 && payload[i + 1] == 0 && payload[i + 2] == 1 {
                if payload[i + 3] & 0x1f == 5 {
                    return true;
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        false
    } else {
        let mut i = 0usize;
        while i + 4 < payload.len() {
            let len =
                u32::from_be_bytes([payload[i], payload[i + 1], payload[i + 2], payload[i + 3]])
                    as usize;
            if payload[i + 4] & 0x1f == 5 {
                return true;
            }
            i = i.saturating_add(4).saturating_add(len);
        }
        false
    }
}

/// Decode one legacy-container frame into `(pts_us, payload)`.
///
/// Returns `None` for an undecodable frame **and for a zero-length payload**:
/// moq-mux closes every group with an empty frame stamped at the next group's
/// start. That frame is a boundary marker, not media; feeding it on would
/// duplicate a timestamp.
#[must_use]
pub fn decode_legacy_frame(wire: Bytes) -> Option<(u64, Bytes)> {
    let frame = hang::container::Frame::decode(wire).ok()?;
    if frame.payload.is_empty() {
        return None;
    }
    let pts = u64::try_from(frame.timestamp.as_micros()).ok()?;
    Some((pts, frame.payload))
}

/// Per-track timestamp guard: a jump over [`DISCONTINUITY_JUMP_US`] or any
/// step backwards flags a discontinuity.
#[derive(Debug, Default)]
pub struct TimestampGuard {
    last: Option<u64>,
}

impl TimestampGuard {
    /// Observe `pts_us`; `true` means a discontinuity precedes it.
    pub fn observe(&mut self, pts_us: u64) -> bool {
        let jump = self
            .last
            .is_some_and(|last| pts_us < last || pts_us - last > DISCONTINUITY_JUMP_US);
        self.last = Some(pts_us);
        jump
    }
}

/// A sync, idempotent session stop signal.
#[derive(Debug, Clone)]
pub struct SessionFence {
    tx: Arc<watch::Sender<Option<EndReason>>>,
}

impl SessionFence {
    fn new() -> Self {
        Self {
            tx: Arc::new(watch::channel(None).0),
        }
    }

    /// End the session with `reason`. The first reason wins; never blocks.
    pub fn fire(&self, reason: EndReason) {
        self.tx.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason);
            true
        });
    }

    /// The reason, once fired.
    #[must_use]
    pub fn reason(&self) -> Option<EndReason> {
        *self.tx.borrow()
    }

    fn subscribe(&self) -> watch::Receiver<Option<EndReason>> {
        self.tx.subscribe()
    }
}

/// What the decode loop takes from the hub when a session's catalog is accepted.
#[derive(Debug, Clone)]
pub struct IngestPublisher {
    /// The bounded unit hand-off.
    pub ring: Arc<IngestRing>,
    /// The accepted renditions.
    pub tracks: Tracks,
    /// Liveness the decoder updates.
    pub status: Arc<IngestStatus>,
    /// Ends the session (the decoder uses it for a resolution/rate refusal).
    pub fence: SessionFence,
    /// The policy limits in force.
    pub limits: IngestLimits,
}

struct Lease {
    lease_id: String,
    generation: u64,
    identity: String,
    grants: Grants,
    expires_at: SystemTime,
    grant_id: Option<String>,
    fence: SessionFence,
    status: Arc<IngestStatus>,
    ring: Option<Arc<IngestRing>>,
    claimed: bool,
    ended_at: Option<Instant>,
}

struct TicketEntry {
    source: String,
    lease_id: String,
    minted: Instant,
}

#[derive(Default)]
struct SourceState {
    leases: Vec<Lease>,
    /// The lease id whose session is live.
    live: Option<String>,
    generation: u64,
    publisher: Option<IngestPublisher>,
}

#[derive(Default)]
struct HubInner {
    sources: HashMap<String, SourceState>,
    tickets: HashMap<[u8; 32], TicketEntry>,
}

/// The ingest registry: configured `moq` sources, their leases, tickets and
/// live sessions, plus the rendezvous the decode loops take publishers from.
pub struct IngestHub {
    policies: HashMap<String, SourcePolicy>,
    inner: Arc<Mutex<HubInner>>,
    live_sessions: Arc<AtomicUsize>,
    limits: IngestLimits,
    shutdown: watch::Sender<bool>,
}

impl std::fmt::Debug for IngestHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestHub")
            .field("sources", &self.policies.keys().collect::<Vec<_>>())
            .field("live_sessions", &self.live_sessions.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

fn digest(ticket: &str) -> [u8; 32] {
    Sha256::digest(ticket.as_bytes()).into()
}

fn fresh_ticket() -> String {
    // Two v4 UUIDs: 244 bits from the OS RNG.
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// The query parameter value, if present.
fn query_param<'q>(query: &'q str, key: &str) -> Option<std::borrow::Cow<'q, str>> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// Replace a `ticket=` / `token=` value in a request target with `<redacted>`,
/// for any log line or error that must mention the target.
#[must_use]
pub fn redact_target(target: &str) -> String {
    let Some((path, _)) = target.split_once('?') else {
        return target.to_owned();
    };
    format!("{path}?<redacted>")
}

impl IngestHub {
    /// A hub for the configured `moq` sources.
    #[must_use]
    pub fn new(policies: HashMap<String, SourcePolicy>) -> Self {
        Self::with_limits(policies, DEFAULT_LIMITS)
    }

    /// A hub with explicit limits (tests).
    #[must_use]
    pub fn with_limits(policies: HashMap<String, SourcePolicy>, limits: IngestLimits) -> Self {
        Self {
            policies,
            inner: Arc::new(Mutex::new(HubInner::default())),
            live_sessions: Arc::new(AtomicUsize::new(0)),
            limits,
            shutdown: watch::channel(false).0,
        }
    }

    /// The source's policy, if it is a configured `moq` source.
    #[must_use]
    pub fn policy(&self, source_id: &str) -> Option<&SourcePolicy> {
        self.policies.get(source_id)
    }

    /// Whether any `moq` source is configured.
    #[must_use]
    pub fn has_sources(&self) -> bool {
        !self.policies.is_empty()
    }

    /// The limits in force.
    #[must_use]
    pub const fn limits(&self) -> &IngestLimits {
        &self.limits
    }

    /// Live sessions right now.
    #[must_use]
    pub fn live_sessions(&self) -> usize {
        self.live_sessions.load(Ordering::Acquire)
    }

    /// End every session (engine shutdown).
    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    fn prune(inner: &mut HubInner, now: Instant) {
        inner
            .tickets
            .retain(|_, t| now.duration_since(t.minted) < TICKET_TTL);
        for state in inner.sources.values_mut() {
            state.leases.retain(|l| {
                l.ended_at
                    .is_none_or(|at| now.duration_since(at) < ENDED_RETENTION)
            });
        }
        // A lease whose ticket expired unclaimed has ended.
        let live_tickets: std::collections::HashSet<&str> = inner
            .tickets
            .values()
            .map(|t| t.lease_id.as_str())
            .collect();
        let mut expired = Vec::new();
        for state in inner.sources.values() {
            for lease in &state.leases {
                if !lease.claimed
                    && lease.ended_at.is_none()
                    && !live_tickets.contains(lease.lease_id.as_str())
                {
                    expired.push(lease.lease_id.clone());
                }
            }
        }
        for state in inner.sources.values_mut() {
            for lease in &mut state.leases {
                if expired.contains(&lease.lease_id) {
                    lease.fence.fire(EndReason::Expired);
                    lease.ended_at = Some(now);
                }
            }
        }
    }

    /// Mint a lease and its ticket for an already-authorized request.
    ///
    /// # Errors
    /// [`LeaseReject`].
    pub fn issue(
        &self,
        source_id: &str,
        request: LeaseRequest,
    ) -> Result<IssuedLease, LeaseReject> {
        let policy = self.policies.get(source_id).ok_or(LeaseReject::NotFound)?;
        let grants = Grants {
            camera: request.grants.camera,
            mic: request.grants.mic && policy.audio,
        };
        if !(grants.camera || grants.mic) || request.expires_at <= SystemTime::now() {
            return Err(LeaseReject::Forbidden);
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().map_err(|_| LeaseReject::Capacity)?;
        Self::prune(&mut inner, now);
        let pending = inner
            .tickets
            .values()
            .filter(|t| t.source == source_id)
            .count();
        let state = inner.sources.entry(source_id.to_owned()).or_default();
        if let Some(live) = &state.live
            && let Some(lease) = state.leases.iter().find(|l| &l.lease_id == live)
            && lease.identity != request.identity
        {
            return Err(LeaseReject::Conflict);
        }
        if pending >= MAX_TICKETS_PER_SOURCE {
            return Err(LeaseReject::Capacity);
        }
        state.generation += 1;
        let generation = state.generation;
        let lease_id = uuid::Uuid::new_v4().simple().to_string();
        state.leases.push(Lease {
            lease_id: lease_id.clone(),
            generation,
            identity: request.identity,
            grants,
            expires_at: request.expires_at,
            grant_id: request.grant_id,
            fence: SessionFence::new(),
            status: Arc::new(IngestStatus::new()),
            ring: None,
            claimed: false,
            ended_at: None,
        });
        let ticket = fresh_ticket();
        inner.tickets.insert(
            digest(&ticket),
            TicketEntry {
                source: source_id.to_owned(),
                lease_id: lease_id.clone(),
                minted: now,
            },
        );
        Ok(IssuedLease {
            lease_id,
            generation,
            ticket,
            grants,
            expires_at: request.expires_at,
        })
    }

    /// Claim the ticket in a CONNECT's `query` for `source_id`, synchronously and
    /// before the transport answers. A `token=` parameter is refused outright.
    /// Same identity: any live session of it is ended `TakenOver`.
    ///
    /// # Errors
    /// [`IngestClaimReject`].
    pub fn claim(
        &self,
        source_id: &str,
        query: Option<&str>,
    ) -> Result<IngestClaim, IngestClaimReject> {
        let query = query.unwrap_or_default();
        if query_param(query, "token").is_some() {
            return Err(IngestClaimReject::Unauthorized);
        }
        let ticket = query_param(query, "ticket").ok_or(IngestClaimReject::Unauthorized)?;
        let key = digest(&ticket);
        let now = Instant::now();
        let mut inner = self.inner.lock().map_err(|_| IngestClaimReject::Capacity)?;
        Self::prune(&mut inner, now);
        // Single use: remove before any further check.
        let entry = inner
            .tickets
            .remove(&key)
            .ok_or(IngestClaimReject::Unauthorized)?;
        if entry.source != source_id {
            // The ticket was burnt; its lease ends.
            if let Some(state) = inner.sources.get_mut(&entry.source)
                && let Some(lease) = state
                    .leases
                    .iter_mut()
                    .find(|l| l.lease_id == entry.lease_id)
            {
                lease.fence.fire(EndReason::Revoked);
                lease.ended_at = Some(now);
            }
            return Err(IngestClaimReject::Forbidden);
        }
        let state = inner
            .sources
            .get_mut(source_id)
            .ok_or(IngestClaimReject::Unauthorized)?;
        let idx = state
            .leases
            .iter()
            .position(|l| l.lease_id == entry.lease_id)
            .ok_or(IngestClaimReject::Unauthorized)?;
        if state.leases[idx].fence.reason().is_some()
            || state.leases[idx].expires_at <= SystemTime::now()
        {
            return Err(IngestClaimReject::Unauthorized);
        }
        let identity = state.leases[idx].identity.clone();
        let mut replaced = None;
        if let Some(live) = state.live.clone()
            && let Some(old) = state.leases.iter().find(|l| l.lease_id == live)
        {
            if old.identity != identity {
                state.leases[idx].fence.fire(EndReason::Revoked);
                state.leases[idx].ended_at = Some(now);
                return Err(IngestClaimReject::Conflict);
            }
            replaced = Some(old.fence.clone());
        }
        let replacing = replaced.is_some();
        if !replacing {
            let taken = self
                .live_sessions
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < MAX_INGEST_SESSIONS).then_some(n + 1)
                });
            if taken.is_err() {
                state.leases[idx].fence.fire(EndReason::Revoked);
                state.leases[idx].ended_at = Some(now);
                return Err(IngestClaimReject::Capacity);
            }
        } else {
            // The replacement inherits the old session's slot; the old session's
            // teardown sees it is no longer live and does not release it.
        }
        if let Some(old) = replaced {
            old.fire(EndReason::TakenOver);
        }
        let ring = Arc::new(IngestRing::default());
        let lease = &mut state.leases[idx];
        lease.claimed = true;
        lease.ring = Some(Arc::clone(&ring));
        state.live = Some(lease.lease_id.clone());
        state.publisher = None;
        let lease = &state.leases[idx];
        Ok(IngestClaim {
            hub: Arc::clone(&self.inner),
            live_sessions: Arc::clone(&self.live_sessions),
            finished: AtomicBool::new(false),
            source_id: source_id.to_owned(),
            lease_id: lease.lease_id.clone(),
            grants: lease.grants,
            expires_at: lease.expires_at,
            grant_id: lease.grant_id.clone(),
            fence: lease.fence.clone(),
            status: Arc::clone(&lease.status),
            ring,
        })
    }

    /// End a lease (and its live session) for `DELETE`. `true` if it was known.
    pub fn release(&self, source_id: &str, lease_id: &str, generation: u64) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let now = Instant::now();
        inner.tickets.retain(|_, t| t.lease_id != lease_id);
        let Some(state) = inner.sources.get_mut(source_id) else {
            return false;
        };
        let Some(lease) = state
            .leases
            .iter_mut()
            .find(|l| l.lease_id == lease_id && l.generation == generation)
        else {
            return false;
        };
        lease.fence.fire(EndReason::Revoked);
        if lease.ended_at.is_none() && !lease.claimed {
            lease.ended_at = Some(now);
        }
        true
    }

    /// The status of one lease, or `None` once unknown.
    #[must_use]
    pub fn status(&self, source_id: &str, lease_id: &str) -> Option<LeaseStatus> {
        let mut inner = self.inner.lock().ok()?;
        Self::prune(&mut inner, Instant::now());
        let state = inner.sources.get(source_id)?;
        let lease = state.leases.iter().find(|l| l.lease_id == lease_id)?;
        let (video, video_ago) = lease.status.recent(&lease.status.video_at_ms);
        let (audio, audio_ago) = lease.status.recent(&lease.status.audio_at_ms);
        let ended = lease.ended_at.is_some();
        let end_reason = if ended { lease.fence.reason() } else { None };
        let state_kind = if ended {
            LeaseState::Ended
        } else if !lease.status.connected.load(Ordering::Acquire) {
            LeaseState::Waiting
        } else if video || audio {
            LeaseState::Receiving
        } else {
            LeaseState::Connected
        };
        Some(LeaseStatus {
            lease_id: lease.lease_id.clone(),
            generation: lease.generation,
            state: state_kind,
            video: video && !ended,
            audio: audio && !ended,
            decoded_keyframe: lease.status.keyframe.load(Ordering::Acquire),
            dropped_units: lease.ring.as_ref().map_or(0, |r| r.dropped()),
            last_media_ms_ago: match (video_ago, audio_ago) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
            end_reason,
        })
    }

    /// The decode loop takes the current publisher for `source_id`, once its
    /// catalog has been accepted. Once taken, the loop owns it until its ring ends.
    #[must_use]
    pub fn take_publisher(&self, source_id: &str) -> Option<IngestPublisher> {
        self.inner
            .lock()
            .ok()?
            .sources
            .get_mut(source_id)?
            .publisher
            .take()
    }

    fn publish(&self, claim: &IngestClaim, tracks: Tracks) {
        if let Ok(mut inner) = self.inner.lock()
            && let Some(state) = inner.sources.get_mut(&claim.source_id)
            && state.live.as_deref() == Some(claim.lease_id.as_str())
        {
            state.publisher = Some(IngestPublisher {
                ring: Arc::clone(&claim.ring),
                tracks,
                status: Arc::clone(&claim.status),
                fence: claim.fence.clone(),
                limits: self.limits,
            });
        }
    }

    fn finish(&self, claim: &IngestClaim) {
        claim.finish();
    }

    /// [`serve`](Self::serve) over an HTTP/3 WebTransport session.
    pub async fn serve_webtransport<S>(
        self: Arc<Self>,
        claim: IngestClaim,
        session: S,
        versions: moq_net::Versions,
    ) where
        S: moq_net::web_transport_trait::Session,
        moq_tokio::transport::Session<S>: moq_net::transport::poll::Boxable,
        <moq_tokio::transport::Session<S> as moq_net::web_transport_trait::poll::Session>::SendStream:
            moq_net::web_transport_trait::MaybeSync,
        <moq_tokio::transport::Session<S> as moq_net::web_transport_trait::poll::Session>::RecvStream:
            moq_net::web_transport_trait::MaybeSync,
{
        self.serve(claim, moq_tokio::transport::Session::new(session), versions)
            .await;
    }

    /// Serve one claimed ingest session on the current runtime until it ends.
    ///
    /// Ends on: publisher close, the fence (revoke / takeover / refusal),
    /// `expires_at`, hub shutdown, or a handshake over [`HANDSHAKE_TIMEOUT`].
    /// A policy end aborts the session with its [`close_code`].
    pub async fn serve<S>(
        self: Arc<Self>,
        claim: IngestClaim,
        session: S,
        versions: moq_net::Versions,
    ) where
        S: moq_net::transport::poll::Boxable,
        S::SendStream: moq_net::web_transport_trait::MaybeSync,
        S::RecvStream: moq_net::web_transport_trait::MaybeSync,
    {
        let mut cancel = claim.fence.subscribe();
        let mut shutdown = self.shutdown.subscribe();
        let deadline = claim
            .expires_at
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        let deadline = tokio::time::Instant::now() + deadline;
        let mut origin_config = moq_net::origin::Config::default();
        origin_config.cache_duration = Duration::from_secs(2);
        origin_config.pool = moq_net::cache::Pool::new(
            moq_net::cache::Config::default()
                .with_capacity(8 * 1024 * 1024u64)
                .with_expiry(Duration::from_secs(2)),
        );
        let origin = moq_tokio::origin::spawn_config(origin_config);
        let consumer = origin.consume();
        let server = moq_net::Server::new().with_versions(versions);
        let handshake = async {
            let request = server
                .accept_request(tokio::time::Instant::now().into_std(), session)
                .await
                .ok()?;
            request.with_subscriber(origin).ok().await.ok()
        };
        let accepted = tokio::select! {
            v = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake) => v.ok().flatten(),
            _ = cancel.wait_for(Option::is_some) => None,
            _ = shutdown.wait_for(|v| *v) => None,
        };
        let Some((moq, driver)) = accepted else {
            self.finish(&claim);
            return;
        };
        let driver = tokio::spawn(moq_net::time::run(driver));
        claim.status.connected.store(true, Ordering::Release);
        tracing::info!(source = %claim.source_id, lease = %claim.lease_id, "moq ingest session up");

        let reader = run_reader(&self, &claim, consumer);
        let end = tokio::select! {
            refusal = reader => refusal.map_or(EndReason::Closed, EndReason::Refused),
            _ = moq.closed() => EndReason::Closed,
            reason = cancel.wait_for(Option::is_some) => reason.ok().and_then(|r| *r).unwrap_or(EndReason::Closed),
            _ = shutdown.wait_for(|v| *v) => EndReason::Shutdown,
            () = tokio::time::sleep_until(deadline) => EndReason::Expired,
        };
        claim.fence.fire(end);
        let end = claim.fence.reason().unwrap_or(end);
        match end.close_code() {
            Some(code) => moq.abort(moq_net::Error::App(code)),
            None => moq.abort(moq_net::Error::Cancel),
        }
        tracing::info!(source = %claim.source_id, lease = %claim.lease_id, reason = end.as_str(), "moq ingest session ended");
        // Let the abort reach the wire, bounded.
        let _ = tokio::time::timeout(Duration::from_millis(500), moq.closed()).await;
        driver.abort();
        self.finish(&claim);
    }
}

/// A claimed ticket: the session's identity, grants, fence and ring.
pub struct IngestClaim {
    hub: Arc<Mutex<HubInner>>,
    live_sessions: Arc<AtomicUsize>,
    finished: AtomicBool,
    source_id: String,
    lease_id: String,
    grants: Grants,
    expires_at: SystemTime,
    grant_id: Option<String>,
    fence: SessionFence,
    status: Arc<IngestStatus>,
    ring: Arc<IngestRing>,
}

impl std::fmt::Debug for IngestClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestClaim")
            .field("source_id", &self.source_id)
            .field("lease_id", &self.lease_id)
            .finish_non_exhaustive()
    }
}

impl Drop for IngestClaim {
    fn drop(&mut self) {
        self.finish();
    }
}

impl IngestClaim {
    /// End this claim: close the ring, record the end, release the live slot
    /// if this claim still holds it. Idempotent; also runs on drop, so a token
    /// the transport discards never leaks a session slot.
    fn finish(&self) {
        if self.finished.swap(true, Ordering::AcqRel) {
            return;
        }
        self.ring.close();
        self.fence.fire(EndReason::Closed);
        let Ok(mut inner) = self.hub.lock() else {
            return;
        };
        let now = Instant::now();
        let Some(state) = inner.sources.get_mut(&self.source_id) else {
            return;
        };
        if let Some(lease) = state
            .leases
            .iter_mut()
            .find(|l| l.lease_id == self.lease_id)
        {
            lease.ended_at = Some(now);
        }
        if state.live.as_deref() == Some(self.lease_id.as_str()) {
            state.live = None;
            state.publisher = None;
            self.live_sessions.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// The account engine-session id, for `bind_session`.
    #[must_use]
    pub fn grant_id(&self) -> Option<&str> {
        self.grant_id.as_deref()
    }

    /// A sync, idempotent closer that ends this session as `Revoked`
    /// (handed to the account `bind_session`).
    pub fn closer(&self) -> Box<dyn FnOnce() + Send> {
        let fence = self.fence.clone();
        Box::new(move || fence.fire(EndReason::Revoked))
    }

    /// End the session before it is served (e.g. `bind_session` refused).
    pub fn refuse(self) {
        self.fence.fire(EndReason::Revoked);
        self.finish();
    }

    /// Hand this claim's ring to the decode loop with `tracks`, as an accepted
    /// catalog does: the transport-free seam for decode tests and probes.
    pub fn publish_tracks(&self, hub: &IngestHub, tracks: Tracks) {
        self.status.connected.store(true, Ordering::Release);
        hub.publish(self, tracks);
    }

    /// The ring units are pushed into (transport-free tests).
    #[must_use]
    pub fn ring(&self) -> &Arc<IngestRing> {
        &self.ring
    }

    /// Source id.
    #[must_use]
    pub fn source_id(&self) -> &str {
        &self.source_id
    }
}

/// Resolve the broadcast and catalog, then pump the accepted tracks into the
/// ring. Returns the refusal that ends the session, or `None` when the
/// publisher went away.
async fn run_reader(
    hub: &IngestHub,
    claim: &IngestClaim,
    consumer: moq_net::origin::Consumer,
) -> Option<Refusal> {
    let limits = hub.limits;
    let mut announced = consumer.announced();
    // Every announce must be exactly the source id; anything else ends the session.
    let broadcast = loop {
        let update = tokio::time::timeout(HANDSHAKE_TIMEOUT, announced.next())
            .await
            .ok()??;
        if !update.kind.is_active() {
            continue;
        }
        if update.prefix.as_str() != claim.source_id {
            return Some(Refusal::WrongNamespace);
        }
        break tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            consumer.request_broadcast(claim.source_id.as_str()),
        )
        .await
        .ok()?
        .ok()?;
    };
    let catalog = match read_catalog(&broadcast, limits.max_catalog).await {
        Ok(c) => c,
        Err(refusal) => return refusal,
    };
    let tracks = match select_tracks(&catalog, claim.grants, &limits) {
        Ok(t) => t,
        Err(refusal) => return Some(refusal),
    };
    hub.publish(claim, tracks.clone());

    let video = tracks.video.clone().map(|track| {
        pump_track(
            broadcast.clone(),
            track.name.clone(),
            UnitKind::Video,
            track.inline,
            limits.max_video_frame,
            Arc::clone(&claim.ring),
        )
    });
    let audio = tracks.audio.clone().map(|track| {
        pump_track(
            broadcast.clone(),
            track.name,
            UnitKind::Audio,
            false,
            limits.max_audio_frame,
            Arc::clone(&claim.ring),
        )
    });
    let watch_announce = async {
        while let Some(update) = announced.next().await {
            if update.kind.is_active() && update.prefix.as_str() != claim.source_id {
                return Some(Refusal::WrongNamespace);
            }
        }
        None
    };
    match (video, audio) {
        (Some(v), Some(a)) => tokio::select! {
            r = v => r,
            r = a => r,
            r = watch_announce => r,
        },
        (Some(v), None) => tokio::select! { r = v => r, r = watch_announce => r },
        (None, Some(a)) => tokio::select! { r = a => r, r = watch_announce => r },
        (None, None) => None,
    }
}

async fn read_catalog(
    broadcast: &moq_net::broadcast::Consumer,
    max: usize,
) -> Result<Bytes, Option<Refusal>> {
    let track = broadcast
        .track("catalog.json")
        .map_err(|_| Some(Refusal::BadCatalog))?;
    let first = async {
        let mut sub = track.subscribe(None).await.ok()?;
        let mut group = sub.recv_group().await.ok()??;
        let mut frame = group.next_frame().await.ok()??;
        Some(if usize::try_from(frame.size).unwrap_or(usize::MAX) > max {
            Err(Refusal::BadCatalog)
        } else {
            frame.read_all().await.map_err(|_| Refusal::BadCatalog)
        })
    };
    match tokio::time::timeout(Duration::from_secs(5), first).await {
        Ok(Some(Ok(bytes))) => Ok(bytes),
        Ok(Some(Err(refusal))) => Err(Some(refusal)),
        Ok(None) => Err(None),
        Err(_) => Err(Some(Refusal::BadCatalog)),
    }
}

async fn pump_track(
    broadcast: moq_net::broadcast::Consumer,
    name: String,
    kind: UnitKind,
    annexb: bool,
    max_frame: usize,
    ring: Arc<IngestRing>,
) -> Option<Refusal> {
    let track = broadcast.track(&name).ok()?;
    let mut sub = track.subscribe(None).await.ok()?;
    let mut guard = TimestampGuard::default();
    let mut first = true;
    loop {
        let mut group = sub.recv_group().await.ok()??;
        loop {
            let Ok(Some(mut frame)) = group.next_frame().await else {
                break;
            };
            // The legacy container adds a varint (≤ 8 bytes) to the payload.
            if usize::try_from(frame.size).unwrap_or(usize::MAX) > max_frame.saturating_add(8) {
                return Some(Refusal::FrameTooLarge);
            }
            let Ok(wire) = frame.read_all().await else {
                break;
            };
            let Some((pts_us, data)) = decode_legacy_frame(wire) else {
                continue;
            };
            let discontinuity = guard.observe(pts_us) || std::mem::take(&mut first);
            let keyframe = kind == UnitKind::Video && au_is_idr(&data, annexb);
            if !ring.try_push(IngestUnit {
                kind,
                data,
                pts_us,
                keyframe,
                discontinuity,
            }) {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    fn hub() -> IngestHub {
        IngestHub::new(HashMap::from([(
            "cam".to_owned(),
            SourcePolicy { audio: true },
        )]))
    }

    fn request(identity: &str) -> LeaseRequest {
        LeaseRequest {
            identity: identity.to_owned(),
            grants: Grants {
                camera: true,
                mic: true,
            },
            expires_at: SystemTime::now() + Duration::from_secs(600),
            grant_id: None,
        }
    }

    fn unit(kind: UnitKind, len: usize, pts_us: u64) -> IngestUnit {
        IngestUnit {
            kind,
            data: Bytes::from(vec![0u8; len]),
            pts_us,
            keyframe: false,
            discontinuity: false,
        }
    }

    #[test]
    fn empty_end_of_group_frame_is_not_media() {
        // moq-mux closes a group with a zero-length frame stamped at the next
        // group's start (observed from moq-ffi 0.4.27): it must be skipped, or
        // the next keyframe would repeat its timestamp.
        let mut wire = bytes::BytesMut::new();
        hang::container::Frame {
            timestamp: hang::container::Timestamp::from_micros(1_000_000).unwrap(),
            payload: Bytes::new(),
        }
        .encode(&mut wire)
        .unwrap();
        assert_eq!(decode_legacy_frame(wire.freeze()), None);

        let mut wire = bytes::BytesMut::new();
        hang::container::Frame {
            timestamp: hang::container::Timestamp::from_micros(1_000_000).unwrap(),
            payload: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
        }
        .encode(&mut wire)
        .unwrap();
        let (pts, payload) = decode_legacy_frame(wire.freeze()).unwrap();
        assert_eq!(pts, 1_000_000);
        assert!(au_is_idr(&payload, true));
    }

    #[test]
    fn idr_detection_annexb_and_avcc() {
        assert!(au_is_idr(
            &[0, 0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 9],
            true
        ));
        assert!(!au_is_idr(&[0, 0, 0, 1, 0x41, 9, 9], true));
        assert!(au_is_idr(
            &[0, 0, 0, 2, 0x09, 0x10, 0, 0, 0, 2, 0x65, 1],
            false
        ));
        assert!(!au_is_idr(&[0, 0, 0, 2, 0x41, 1], false));
        assert!(
            !au_is_idr(&[0, 0, 0xff, 0xff, 0x41], false),
            "a bad length never panics"
        );
    }

    #[test]
    fn timestamp_guard_flags_jumps_and_backwards() {
        let mut g = TimestampGuard::default();
        assert!(!g.observe(0));
        assert!(!g.observe(33_333));
        assert!(g.observe(10), "backwards");
        assert!(g.observe(10 + DISCONTINUITY_JUMP_US + 1), "forward jump");
        assert!(!g.observe(10 + DISCONTINUITY_JUMP_US + 2));
    }

    #[test]
    fn ring_is_bounded_drop_oldest_and_flags_the_gap() {
        let ring = IngestRing::with_caps(4, 4, 1_000);
        for i in 0..10 {
            assert!(ring.try_push(unit(UnitKind::Video, 10, i)));
        }
        assert_eq!(ring.dropped(), 6);
        let first = ring.pop().unwrap();
        assert_eq!(first.pts_us, 6, "oldest dropped first");
        // The surviving tail was pushed after the drops: its newest carries the gap.
        let rest: Vec<_> = std::iter::from_fn(|| ring.pop()).collect();
        assert!(rest.iter().any(|u| u.discontinuity) || first.discontinuity);
        // Byte cap: three 400-byte units cannot fit in 1000.
        for i in 0..3 {
            ring.try_push(unit(UnitKind::Video, 400, 100 + i));
        }
        assert!(ring.held_bytes() <= 1_000);
        // An oversize unit is dropped alone.
        ring.try_push(unit(UnitKind::Video, 5_000, 200));
        assert!(ring.held_bytes() <= 1_000);
        ring.close();
        assert!(!ring.try_push(unit(UnitKind::Audio, 1, 1)));
    }

    #[test]
    fn ring_interleaves_by_timestamp() {
        let ring = IngestRing::default();
        ring.try_push(unit(UnitKind::Video, 1, 100));
        ring.try_push(unit(UnitKind::Audio, 1, 50));
        ring.try_push(unit(UnitKind::Audio, 1, 150));
        let order: Vec<u64> = std::iter::from_fn(|| ring.pop())
            .map(|u| u.pts_us)
            .collect();
        assert_eq!(order, vec![50, 100, 150]);
    }

    #[test]
    fn tickets_are_single_use_and_token_is_refused() {
        let hub = hub();
        let lease = hub.issue("cam", request("a")).unwrap();
        assert!(
            !format!("{lease:?}").contains(&lease.ticket),
            "Debug redacts"
        );
        assert_eq!(
            hub.claim("cam", Some(&format!("token={}", lease.ticket)))
                .unwrap_err(),
            IngestClaimReject::Unauthorized
        );
        assert_eq!(
            hub.claim("cam", Some(&format!("ticket={}&token=x", lease.ticket)))
                .unwrap_err(),
            IngestClaimReject::Unauthorized,
            "token= refuses even alongside a ticket"
        );
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        assert!(!format!("{claim:?}").contains(&lease.ticket));
        assert_eq!(
            hub.claim("cam", Some(&format!("ticket={}", lease.ticket)))
                .unwrap_err(),
            IngestClaimReject::Unauthorized,
            "single use"
        );
        assert_eq!(hub.live_sessions(), 1);
        hub.finish(&claim);
        assert_eq!(hub.live_sessions(), 0);
    }

    #[test]
    fn a_ticket_for_another_source_is_forbidden_and_burnt() {
        let hub = IngestHub::new(HashMap::from([
            ("cam".to_owned(), SourcePolicy { audio: true }),
            ("cam2".to_owned(), SourcePolicy { audio: true }),
        ]));
        let lease = hub.issue("cam", request("a")).unwrap();
        let q = format!("ticket={}", lease.ticket);
        assert_eq!(
            hub.claim("cam2", Some(&q)).unwrap_err(),
            IngestClaimReject::Forbidden
        );
        assert_eq!(
            hub.claim("cam", Some(&q)).unwrap_err(),
            IngestClaimReject::Unauthorized
        );
    }

    #[test]
    fn same_identity_replaces_and_another_identity_conflicts() {
        let hub = hub();
        let first = hub.issue("cam", request("phone-a")).unwrap();
        let claim_a = hub
            .claim("cam", Some(&format!("ticket={}", first.ticket)))
            .unwrap();
        assert_eq!(
            hub.issue("cam", request("phone-b")).unwrap_err(),
            LeaseReject::Conflict
        );
        let again = hub.issue("cam", request("phone-a")).unwrap();
        let claim_b = hub
            .claim("cam", Some(&format!("ticket={}", again.ticket)))
            .unwrap();
        assert_eq!(claim_a.fence.reason(), Some(EndReason::TakenOver));
        assert_eq!(hub.live_sessions(), 1, "the replacement inherits the slot");
        // The old session's teardown must not release the new one's slot.
        hub.finish(&claim_a);
        assert_eq!(hub.live_sessions(), 1);
        let status = hub.status("cam", &first.lease_id).unwrap();
        assert_eq!(status.state, LeaseState::Ended);
        assert_eq!(status.end_reason, Some(EndReason::TakenOver));
        hub.finish(&claim_b);
        assert_eq!(hub.live_sessions(), 0);
    }

    #[test]
    fn a_lease_minted_before_another_publisher_took_over_conflicts_at_claim() {
        let hub = hub();
        let b = hub.issue("cam", request("phone-b")).unwrap();
        let a = hub.issue("cam", request("phone-a")).unwrap();
        let _live = hub
            .claim("cam", Some(&format!("ticket={}", a.ticket)))
            .unwrap();
        assert_eq!(
            hub.claim("cam", Some(&format!("ticket={}", b.ticket)))
                .unwrap_err(),
            IngestClaimReject::Conflict
        );
    }

    #[test]
    fn release_and_closer_end_the_live_session() {
        let hub = hub();
        let lease = hub.issue("cam", request("a")).unwrap();
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        assert!(hub.release("cam", &lease.lease_id, lease.generation));
        assert_eq!(claim.fence.reason(), Some(EndReason::Revoked));
        assert!(
            !hub.release("cam", &lease.lease_id, lease.generation + 7),
            "wrong generation"
        );

        let lease = hub.issue("cam", request("a")).unwrap();
        let claim2 = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        let closer = claim2.closer();
        closer();
        assert_eq!(claim2.fence.reason(), Some(EndReason::Revoked));
    }

    #[test]
    fn mic_is_not_granted_when_the_source_refuses_audio() {
        let hub = IngestHub::new(HashMap::from([(
            "cam".to_owned(),
            SourcePolicy { audio: false },
        )]));
        let lease = hub.issue("cam", request("a")).unwrap();
        assert!(lease.grants.camera && !lease.grants.mic);
        assert_eq!(
            hub.issue("nope", request("a")).unwrap_err(),
            LeaseReject::NotFound
        );
        let mut expired = request("a");
        expired.expires_at = SystemTime::now() - Duration::from_secs(1);
        assert_eq!(
            hub.issue("cam", expired).unwrap_err(),
            LeaseReject::Forbidden
        );
    }

    #[test]
    fn ticket_issue_is_capped_per_source() {
        let hub = hub();
        for _ in 0..MAX_TICKETS_PER_SOURCE {
            hub.issue("cam", request("a")).unwrap();
        }
        assert_eq!(
            hub.issue("cam", request("a")).unwrap_err(),
            LeaseReject::Capacity
        );
    }

    fn catalog(video: &str, audio: &str) -> Vec<u8> {
        format!(r#"{{"video":{{"renditions":{{{video}}}}},"audio":{{"renditions":{{{audio}}}}}}}"#)
            .into_bytes()
    }

    #[test]
    fn catalog_policy() {
        let both = Grants {
            camera: true,
            mic: true,
        };
        let v = r#""0.avc3":{"codec":"avc3.42c00d","codedWidth":1280,"codedHeight":720,"framerate":30.0,"container":{"kind":"legacy"}}"#;
        let a = r#""1.aac":{"codec":"mp4a.40.2","sampleRate":48000,"numberOfChannels":1,"description":"1188"}"#;
        let t = select_tracks(&catalog(v, a), both, &DEFAULT_LIMITS).unwrap();
        assert!(t.video.as_ref().unwrap().inline);
        assert_eq!(
            t.audio.unwrap().codec,
            AudioCodec::Aac {
                asc: Bytes::from_static(&[0x11, 0x88])
            }
        );
        let cam_only = Grants {
            camera: true,
            mic: false,
        };
        assert_eq!(
            select_tracks(&catalog(v, a), cam_only, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::UngrantedTrack
        );
        assert!(DEFAULT_LIMITS.allows_size(1088, 1920));
        assert!(!DEFAULT_LIMITS.allows_size(1200, 1920));
        assert!(!DEFAULT_LIMITS.allows_size(1080, 2160));
        let uhd = r#""v":{"codec":"avc3.640033","codedWidth":3840,"codedHeight":2160}"#;
        assert_eq!(
            select_tracks(&catalog(uhd, ""), both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::ResolutionTooHigh
        );
        let fast =
            r#""v":{"codec":"avc3.640028","codedWidth":1920,"codedHeight":1080,"framerate":120.0}"#;
        assert_eq!(
            select_tracks(&catalog(fast, ""), both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::FrameRateTooHigh
        );
        let p60 =
            r#""v":{"codec":"avc3.64002a","codedWidth":1920,"codedHeight":1080,"framerate":60.0}"#;
        assert!(select_tracks(&catalog(p60, ""), both, &DEFAULT_LIMITS).is_ok());
        let hevc = r#""v":{"codec":"hvc1.1.6.L93.B0"}"#;
        assert_eq!(
            select_tracks(&catalog(hevc, ""), both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::UnsupportedCodec
        );
        let avc1_no_desc = r#""v":{"codec":"avc1.42c00d"}"#;
        assert_eq!(
            select_tracks(&catalog(avc1_no_desc, ""), both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::UnsupportedCodec
        );
        let cmaf = r#""v":{"codec":"avc3.42c00d","container":{"kind":"cmaf","init":"AAAA"}}"#;
        assert_eq!(
            select_tracks(&catalog(cmaf, ""), both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::UnsupportedCodec
        );
        let a44 = r#""a":{"codec":"opus","sampleRate":44100,"numberOfChannels":2}"#;
        assert_eq!(
            select_tracks(&catalog("", a44), both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::UnsupportedCodec
        );
        let two = format!("{a},{}", a.replace("1.aac", "2.aac"));
        assert_eq!(
            select_tracks(&catalog(v, &two), both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::UnsupportedCodec
        );
        // Portrait: a tall coded size is accepted as is (both axes within the cap
        // either way round), and a quarter-turn rotation is carried.
        let tall = r#""v":{"codec":"avc3.640028","codedWidth":1080,"codedHeight":1920}"#;
        let t = select_tracks(&catalog(tall, ""), both, &DEFAULT_LIMITS).unwrap();
        assert_eq!(t.video.unwrap().coded, Some((1080, 1920)));
        let rotated = format!(r#"{{"video":{{"renditions":{{{v}}},"rotation":270}}}}"#);
        assert_eq!(
            select_tracks(rotated.as_bytes(), both, &DEFAULT_LIMITS)
                .unwrap()
                .video
                .unwrap()
                .quarter_turns,
            3
        );
        let skew = format!(r#"{{"video":{{"renditions":{{{v}}},"rotation":45}}}}"#);
        assert_eq!(
            select_tracks(skew.as_bytes(), both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::UnsupportedCodec
        );
        let huge = vec![b' '; DEFAULT_LIMITS.max_catalog + 1];
        assert_eq!(
            select_tracks(&huge, both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::BadCatalog
        );
        assert_eq!(
            select_tracks(b"{not json", both, &DEFAULT_LIMITS).unwrap_err(),
            Refusal::BadCatalog
        );
    }

    #[test]
    fn redact_target_hides_the_query() {
        assert_eq!(
            redact_target("/moq/ingest/cam?ticket=abc"),
            "/moq/ingest/cam?<redacted>"
        );
        assert_eq!(redact_target("/moq/ingest/cam"), "/moq/ingest/cam");
    }
}
