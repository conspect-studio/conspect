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
/// Policy: how long a source stays reserved for its last publisher after a
/// session ends without an explicit stop (loss, idle timeout, network
/// change, engine restart). The same publisher may redial at any time in it;
/// another publisher gets `409` until it passes or an operator ends it.
pub const RESERVATION_GRACE: Duration = Duration::from_secs(15 * 60);
/// Flood line: oversize frames within [`FLOOD_WINDOW`] beyond which the
/// peer is logged as flooding (never refused at runtime). A real encoder
/// overshoots once per keyframe at worst.
pub const FLOOD_OVERSIZE_FRAMES: u32 = 120;
/// The window [`FLOOD_OVERSIZE_FRAMES`] is counted over.
pub const FLOOD_WINDOW: Duration = Duration::from_secs(10);
/// How long a degradation stays in the status after it last happened.
pub const DEGRADED_WINDOW: Duration = Duration::from_secs(5);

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
    /// Revoked by the account (a generic revoke; the app retries).
    pub const REVOKED: u16 = 403;
    /// An operator deliberately ended the publish (waits for a person).
    pub const OPERATOR_ENDED: u16 = 410;
    /// The source was removed from the configuration (`source_removed`).
    pub const SOURCE_REMOVED: u16 = 404;
    /// The account member was removed (waits for a person).
    pub const MEMBER_REMOVED: u16 = 423;
    /// The engine was unlinked from the account (waits for a person).
    pub const ENGINE_UNLINKED: u16 = 424;
    /// Reserved: authorization expiry does not close a live session.
    pub const EXPIRED: u16 = 408;
    /// A **different** installation took the source (waits for a person).
    /// The same installation redialling supersedes silently instead.
    pub const TAKEN_OVER: u16 = 409;
    /// The publish violates policy (namespace, grant, codec, size, rate).
    pub const REFUSED: u16 = 422;
}

/// Why a session ended (the lease status `end_reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The publisher closed the session or the transport dropped.
    Closed,
    /// The same publisher's newer session replaced this one (its own redial).
    /// Closed without an application code; nothing for the app to act on.
    Superseded,
    /// A different publisher identity took the source. Not produced today:
    /// a different identity gets `409` at lease time while the source is
    /// live or reserved, and can only publish after an operator end.
    TakenOver,
    /// The publisher's own `DELETE` (an explicit stop).
    Stopped,
    /// An operator deliberately ended the publish.
    OperatorEnded,
    /// The account member behind the session was removed.
    MemberRemoved,
    /// The engine was unlinked from the account.
    EngineUnlinked,
    /// A generic account revoke.
    Revoked,
    /// The lease's ticket was never claimed within [`TICKET_TTL`]. A live
    /// session is never cut by authorization expiry.
    Expired,
    /// A policy refusal ([`Refusal`]).
    Refused(Refusal),
    /// The engine shut down.
    Shutdown,
    /// The source was removed from the configuration.
    SourceRemoved,
}

impl EndReason {
    /// The stable wire name (`end_reason` in the status JSON).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Superseded => "superseded",
            Self::TakenOver => "taken_over",
            Self::Stopped => "stopped",
            Self::OperatorEnded => "operator_ended",
            Self::MemberRemoved => "member_removed",
            Self::EngineUnlinked => "engine_unlinked",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
            Self::Refused(_) => "refused",
            Self::Shutdown => "shutdown",
            Self::SourceRemoved => "source_removed",
        }
    }

    /// Whether this end is a person's decision: the publisher should wait
    /// for a person instead of redialling.
    #[must_use]
    pub const fn needs_person(self) -> bool {
        matches!(
            self,
            Self::TakenOver
                | Self::OperatorEnded
                | Self::MemberRemoved
                | Self::EngineUnlinked
                | Self::SourceRemoved
        )
    }

    /// Whether this end frees the source (no redial reservation is kept).
    #[must_use]
    pub const fn frees_source(self) -> bool {
        matches!(
            self,
            Self::Stopped
                | Self::OperatorEnded
                | Self::MemberRemoved
                | Self::EngineUnlinked
                | Self::Revoked
                | Self::Refused(_)
                | Self::SourceRemoved
        )
    }

    /// The application close code the session is aborted with, if any.
    #[must_use]
    pub const fn close_code(self) -> Option<u16> {
        match self {
            Self::Closed | Self::Shutdown | Self::Superseded | Self::Stopped => None,
            Self::TakenOver => Some(close_code::TAKEN_OVER),
            Self::OperatorEnded => Some(close_code::OPERATOR_ENDED),
            Self::SourceRemoved => Some(close_code::SOURCE_REMOVED),
            Self::MemberRemoved => Some(close_code::MEMBER_REMOVED),
            Self::EngineUnlinked => Some(close_code::ENGINE_UNLINKED),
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

/// A runtime limit the session degraded on instead of closing (the status
/// `degraded` field). Each one drops media, resyncs at the next keyframe and
/// keeps the session; only the hostile magnitudes in the design note refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Degradation {
    /// An access unit over the frame cap was dropped.
    FrameTooLarge = 1,
    /// Decoded pictures over the size cap were dropped.
    ResolutionTooHigh = 2,
    /// The measured rate is over the cap.
    FrameRateTooHigh = 3,
    /// The decoder rejected data; it resyncs at the next keyframe.
    DecodeError = 4,
    /// The bounded ring dropped units (the decoder fell behind).
    Overflow = 5,
    /// A timestamp jump or step backwards re-anchored timing.
    TimestampJump = 6,
}

impl Degradation {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FrameTooLarge => "frame_too_large",
            Self::ResolutionTooHigh => "resolution_too_high",
            Self::FrameRateTooHigh => "frame_rate_too_high",
            Self::DecodeError => "decode_error",
            Self::Overflow => "overflow",
            Self::TimestampJump => "timestamp_jump",
        }
    }

    const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::FrameTooLarge,
            2 => Self::ResolutionTooHigh,
            3 => Self::FrameRateTooHigh,
            4 => Self::DecodeError,
            5 => Self::Overflow,
            6 => Self::TimestampJump,
            _ => return None,
        })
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

/// Why a static-token lease is refused ([`IngestHub::issue_with_token`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenIssueReject {
    /// Not a configured `moq` source.
    NotFound,
    /// The source has no static token (other credentials still work).
    NoToken,
    /// Not the source's token.
    Mismatch,
    /// A token this source used to have: the operator changed or removed
    /// it. A person must give the publisher the new one.
    Changed,
    /// The token matched; the lease itself was refused.
    Lease(LeaseReject),
}

/// The live definition of one `moq` source: its policy and (as a digest) its
/// static token, swapped together so a lease never sees one without the
/// other.
#[derive(Clone, Default)]
struct SourceDef {
    policy: SourcePolicy,
    token: Option<[u8; 32]>,
    /// Digests of this source's previous tokens (newest last, bounded), so a
    /// redial with a rotated-out token gets [`TokenIssueReject::Changed`].
    retired: Vec<[u8; 32]>,
}

/// How many rotated-out tokens a source remembers (for the reason only).
const RETIRED_TOKENS: usize = 4;

/// Constant-time equality of two digests.
fn same_digest(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A static token was refused by [`IngestHub::set_source`] (the previous
/// definition stays in force).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSourceToken;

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
#[derive(Debug, Clone, Default)]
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
    /// The latest runtime degradation within [`DEGRADED_WINDOW`].
    pub degraded: Option<Degradation>,
    /// Once ended without an explicit stop: how long the source stays
    /// reserved for this publisher to redial.
    pub reserved_ms: Option<u64>,
    /// How far behind real time the source is played (ms).
    pub lead_ms: u64,
    /// Audio re-anchors this session (the first anchor included).
    pub audio_reanchors: u64,
    /// Audio discarded as late this session (ms): stalls longer than the
    /// lead.
    pub audio_late_discarded_ms: u64,
}

/// Decoder-side liveness the status reads. Shared, lock-free.
#[derive(Debug)]
pub struct IngestStatus {
    origin: Instant,
    connected: AtomicBool,
    video_at_ms: AtomicU64,
    audio_at_ms: AtomicU64,
    keyframe: AtomicBool,
    degraded: std::sync::atomic::AtomicU8,
    degraded_at_ms: AtomicU64,
    counters: [AtomicU64; 4],
    /// The audio cushion: [re-anchors, late audio discarded (48 kHz
    /// frames), buffered ahead of the bus at the last block (48 kHz frames)].
    cushion: [AtomicU64; 3],
    /// Arrived too old to use: [video, audio].
    loss: [TrackLoss; 2],
}

/// Cumulative per-session decode counters (receiver evidence).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestCounters {
    /// Pictures decoded.
    pub video_frames: u64,
    /// Audio blocks decoded.
    pub audio_frames: u64,
    /// IDR access units handed to the video decoder.
    pub idr_frames: u64,
    /// Encoded bytes handed to the decoders.
    pub bytes: u64,
    /// Times the audio was re-anchored to the programme (the session's
    /// first anchor included): each one is a seam in its timeline.
    pub audio_reanchors: u64,
    /// Audio that arrived behind the programme (a stall longer than the
    /// lead) and was discarded, in ms.
    pub audio_late_discarded_ms: u64,
    /// The audio cushion the placer holds, smoothed over 4 s: real audio
    /// ahead of the programme bus, in ms (0 before the first block). What a
    /// stall is absorbed by, and the delay a listener hears on top of the
    /// bus. It lags a change by seconds (joining, a stall, a lead change):
    /// read it in steady state.
    pub audio_buffered_ms: u64,
}

impl IngestStatus {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            connected: AtomicBool::new(false),
            video_at_ms: AtomicU64::new(0),
            audio_at_ms: AtomicU64::new(0),
            keyframe: AtomicBool::new(false),
            degraded: std::sync::atomic::AtomicU8::new(0),
            degraded_at_ms: AtomicU64::new(0),
            counters: Default::default(),
            cushion: Default::default(),
            loss: Default::default(),
        }
    }

    /// What `kind` lost as too old (groups/units the transport or the
    /// reorder budget abandoned), cumulative for the session.
    #[must_use]
    pub fn loss(&self, kind: UnitKind) -> &TrackLoss {
        match kind {
            UnitKind::Video => &self.loss[0],
            UnitKind::Audio => &self.loss[1],
        }
    }

    /// The cumulative decode counters.
    #[must_use]
    pub fn counters(&self) -> IngestCounters {
        IngestCounters {
            video_frames: self.counters[0].load(Ordering::Relaxed),
            audio_frames: self.counters[1].load(Ordering::Relaxed),
            idr_frames: self.counters[2].load(Ordering::Relaxed),
            bytes: self.counters[3].load(Ordering::Relaxed),
            audio_reanchors: self.cushion[0].load(Ordering::Relaxed),
            audio_late_discarded_ms: self.cushion[1].load(Ordering::Relaxed) / 48,
            audio_buffered_ms: self.cushion[2].load(Ordering::Relaxed) / 48,
        }
    }

    /// The audio cushion re-anchored `reanchors` more times and discarded
    /// `late_frames` more 48 kHz frames as late.
    pub fn add_audio_cushion(&self, reanchors: u64, late_frames: u64) {
        self.cushion[0].fetch_add(reanchors, Ordering::Relaxed);
        self.cushion[1].fetch_add(late_frames, Ordering::Relaxed);
    }

    /// The cushion held after the last placed block (48 kHz frames). A
    /// relaxed store from the decode thread; nothing waits on it.
    pub fn set_audio_buffered(&self, frames: u64) {
        self.cushion[2].store(frames, Ordering::Relaxed);
    }

    /// An IDR access unit was handed to the video decoder.
    pub fn count_idr(&self) {
        self.counters[2].fetch_add(1, Ordering::Relaxed);
    }

    /// Encoded bytes handed to a decoder.
    pub fn add_bytes(&self, n: usize) {
        self.counters[3].fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    }

    /// The decoder produced a picture (`keyframe`: it came from an IDR).
    pub fn mark_video_decoded(&self, keyframe: bool) {
        self.video_at_ms.store(self.now_ms(), Ordering::Release);
        self.counters[0].fetch_add(1, Ordering::Relaxed);
        if keyframe {
            self.keyframe.store(true, Ordering::Release);
        }
    }

    /// The decoder produced audio.
    pub fn mark_audio_decoded(&self) {
        self.audio_at_ms.store(self.now_ms(), Ordering::Release);
        self.counters[1].fetch_add(1, Ordering::Relaxed);
    }

    /// The session degraded on `what` (dropped and resynced, not closed).
    pub fn mark_degraded(&self, what: Degradation) {
        self.degraded.store(what as u8, Ordering::Release);
        self.degraded_at_ms.store(self.now_ms(), Ordering::Release);
    }

    /// The degradation reported right now (within [`DEGRADED_WINDOW`]).
    #[must_use]
    pub fn degraded_now(&self) -> Option<Degradation> {
        self.degraded()
    }

    fn degraded(&self) -> Option<Degradation> {
        let at = self.degraded_at_ms.load(Ordering::Acquire);
        if at == 0 || u128::from(self.now_ms().saturating_sub(at)) > DEGRADED_WINDOW.as_millis() {
            return None;
        }
        Degradation::from_u8(self.degraded.load(Ordering::Acquire))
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

    /// Flag a gap on the next unit of `kind` (a unit was dropped before the
    /// ring, e.g. an oversized frame): the decoder resyncs at a keyframe.
    pub fn mark_gap(&self, kind: UnitKind) {
        if let Ok(mut inner) = self.inner.lock() {
            set_gap(&mut inner, kind);
        }
        self.dropped.fetch_add(1, Ordering::Relaxed);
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
    /// The catalog's `video.flip`, recorded only: the engine never mirrors
    /// (phones send un-mirrored pixels; `flip` describes their own
    /// preview), so it is neither applied nor refused.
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

/// The session's accepted renditions. A catalog update replaces them
/// mid-session (video dropped for heat, camera taken, an encoder restart with
/// a new coded size); the decoder polls [`version`](Self::version).
#[derive(Debug, Default)]
pub struct TracksCell {
    version: AtomicU64,
    tracks: Mutex<Tracks>,
}

impl TracksCell {
    /// A cell holding `tracks` (version 1).
    #[must_use]
    pub fn new(tracks: Tracks) -> Self {
        Self {
            version: AtomicU64::new(1),
            tracks: Mutex::new(tracks),
        }
    }

    /// Bumped on every change.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// The current renditions.
    #[must_use]
    pub fn get(&self) -> Tracks {
        self.tracks.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// Replace the renditions; a no-op when unchanged.
    pub fn set(&self, tracks: Tracks) {
        if let Ok(mut current) = self.tracks.lock()
            && *current != tracks
        {
            *current = tracks;
            self.version.fetch_add(1, Ordering::AcqRel);
        }
    }
}

/// What the decode loop takes from the hub when a session's catalog is accepted.
#[derive(Debug, Clone)]
pub struct IngestPublisher {
    /// The bounded unit hand-off.
    pub ring: Arc<IngestRing>,
    /// The accepted renditions (may change mid-session).
    pub tracks: Arc<TracksCell>,
    /// Liveness the decoder updates.
    pub status: Arc<IngestStatus>,
    /// Ends the session (the decoder uses it only for a hostile rate).
    pub fence: SessionFence,
    /// The policy limits in force.
    pub limits: IngestLimits,
}

struct Lease {
    lease_id: String,
    generation: u64,
    identity: IdentityKey,
    grants: Grants,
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

/// A publisher identity as the hub keeps it: a keyed hash, so neither memory
/// dumps nor the persisted file hold the identity itself.
type IdentityKey = [u8; 32];

/// HMAC-SHA-256 (RFC 2104) of `identity` under the hub's secret.
fn identity_key(secret: &[u8; 32], identity: &str) -> IdentityKey {
    let pad = |byte: u8| {
        let mut block = [byte; 64];
        for (b, k) in block.iter_mut().zip(secret) {
            *b ^= k;
        }
        block
    };
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(identity.as_bytes())
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn unhex(text: &str) -> Option<IdentityKey> {
    let mut out = [0u8; 32];
    if text.len() != 64 {
        return None;
    }
    let (pairs, _) = text.as_bytes().as_chunks::<2>();
    for (slot, pair) in out.iter_mut().zip(pairs) {
        *slot = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

/// A source held for one publisher identity. `until: None` while its
/// session is live; a deadline once it ended without an explicit stop. The
/// deadline is monotonic while running (a wall-clock step cannot stretch or
/// cut it); the wall clock is used only to persist it across a restart, and
/// a restored deadline is clamped to [`RESERVATION_GRACE`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reservation {
    identity: IdentityKey,
    until: Option<Instant>,
    /// The account grant the holder published under: revoking it drops the
    /// reservation too.
    grant_id: Option<String>,
}

impl Reservation {
    fn active(&self, now: Instant) -> bool {
        self.until.is_none_or(|until| until > now)
    }

    fn holds_against(&self, identity: &IdentityKey, now: Instant) -> bool {
        self.active(now) && &self.identity != identity
    }

    fn left(&self, now: Instant) -> Option<Duration> {
        self.until.map(|until| until.saturating_duration_since(now))
    }
}

/// Where reservations persist across an engine restart (written off the
/// data plane: control-plane and session tasks only, after the hub lock).
#[derive(Debug, Default)]
struct ReservationStore {
    path: Mutex<Option<std::path::PathBuf>>,
    /// The one writer: held across a disk write (never with the hub lock),
    /// holding the sequence of the last snapshot written. A snapshot older
    /// than it is skipped, so the file only ever moves forward.
    written: Mutex<u64>,
}

/// Write `bytes` to `path` atomically and privately: a uniquely named
/// sibling temp file created `0600`, synced, then renamed over `path`.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let name = path
        .file_name()
        .map_or_else(|| "moq".into(), |n| n.to_string_lossy().into_owned());
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let written = options.open(&tmp).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    let renamed = written.and_then(|()| std::fs::rename(&tmp, path));
    if renamed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    renamed?;
    // The rename itself is durable only once the directory is synced.
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

impl ReservationStore {
    fn write(&self, snapshot: &Snapshot) {
        let Some(path) = self.path.lock().ok().and_then(|p| p.clone()) else {
            return;
        };
        let Ok(mut written) = self.written.lock() else {
            return;
        };
        if snapshot.seq <= *written {
            return; // a newer snapshot is already on disk
        }
        let (now, wall) = (Instant::now(), SystemTime::now());
        let map: serde_json::Map<String, serde_json::Value> = snapshot
            .entries
            .iter()
            .map(|(source, r)| {
                let until = r.left(now).and_then(|left| {
                    (wall + left)
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .ok()
                        .and_then(|d| u64::try_from(d.as_millis()).ok())
                });
                (
                    source.clone(),
                    serde_json::json!({
                        "identity_hmac": hex(&r.identity),
                        "until_unix_ms": until,
                        "grant_id": r.grant_id,
                    }),
                )
            })
            .collect();
        let result = serde_json::to_vec(&serde_json::Value::Object(map))
            .map_err(std::io::Error::other)
            .and_then(|bytes| write_private(&path, &bytes));
        match result {
            Ok(()) => *written = snapshot.seq,
            Err(err) => tracing::warn!(error = %err, "moq ingest reservations not persisted"),
        }
    }
}

/// The hub's identity-hash secret, kept beside the reservation file (`0600`)
/// so a restart can match the restored hashes; created on first use.
fn load_or_create_secret(path: &std::path::Path) -> Option<[u8; 32]> {
    if let Ok(text) = std::fs::read_to_string(path) {
        return unhex(text.trim());
    }
    let secret = fresh_secret();
    write_private(path, hex(&secret).as_bytes()).ok()?;
    Some(secret)
}

fn fresh_secret() -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    out[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    out
}

/// Reservations copied under the hub lock, numbered in lock order so the
/// writer can tell a newer snapshot from an older one written late.
struct Snapshot {
    seq: u64,
    entries: Vec<(String, Reservation)>,
}

fn reservation_snapshot(inner: &mut HubInner) -> Snapshot {
    inner.persist_seq += 1;
    Snapshot {
        seq: inner.persist_seq,
        entries: reservation_entries(inner),
    }
}

fn reservation_entries(inner: &HubInner) -> Vec<(String, Reservation)> {
    let now = Instant::now();
    inner
        .sources
        .iter()
        .filter_map(|(id, state)| {
            state
                .reserved
                .as_ref()
                .filter(|r| r.active(now))
                .map(|r| (id.clone(), r.clone()))
        })
        .collect()
}

#[derive(Default)]
struct SourceState {
    /// Held for one publisher identity (live, or redial grace).
    reserved: Option<Reservation>,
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
    /// Sequence of the last reservation snapshot taken (under this lock).
    persist_seq: u64,
}

/// A test seam: the step it runs at, and what runs there.
#[cfg(test)]
type PauseHook = (&'static str, Box<dyn FnOnce() + Send>);

/// The ingest registry: configured `moq` sources, their leases, tickets and
/// live sessions, plus the rendezvous the decode loops take publishers from.
pub struct IngestHub {
    /// The configured `moq` sources; changed live by the engine.
    /// Held only to clone one definition or to swap one in; the media path
    /// and the output clock never take it.
    policies: std::sync::RwLock<HashMap<String, SourceDef>>,
    /// Keys publisher identities ([`identity_key`]).
    secret: Arc<Mutex<[u8; 32]>>,
    inner: Arc<Mutex<HubInner>>,
    store: Arc<ReservationStore>,
    /// Test seam: run once at a named step, to force an interleaving.
    #[cfg(test)]
    pause: Mutex<Option<PauseHook>>,
    live_sessions: Arc<AtomicUsize>,
    limits: IngestLimits,
    shutdown: watch::Sender<bool>,
    /// Each source's track budget ([`track_budget`] of its lead), followed
    /// live by its running pumps.
    budgets: Mutex<HashMap<String, watch::Sender<Duration>>>,
    /// Each source's lead as set ([`DEFAULT_LEAD`] until then). A leaf
    /// lock: nothing else is taken while it is held.
    leads: std::sync::RwLock<HashMap<String, Duration>>,
}

impl std::fmt::Debug for IngestHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IngestHub")
            .field(
                "sources",
                &self
                    .policies
                    .read()
                    .map(|p| p.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default(),
            )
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
            policies: std::sync::RwLock::new(
                policies
                    .into_iter()
                    .map(|(id, policy)| {
                        (
                            id,
                            SourceDef {
                                policy,
                                ..SourceDef::default()
                            },
                        )
                    })
                    .collect(),
            ),
            secret: Arc::new(Mutex::new(fresh_secret())),
            inner: Arc::new(Mutex::new(HubInner::default())),
            #[cfg(test)]
            pause: Mutex::new(None),
            store: Arc::new(ReservationStore::default()),
            live_sessions: Arc::new(AtomicUsize::new(0)),
            limits,
            shutdown: watch::channel(false).0,
            budgets: Mutex::new(HashMap::new()),
            leads: std::sync::RwLock::new(HashMap::new()),
        }
    }

    /// The source's policy, if it is a configured `moq` source.
    #[must_use]
    pub fn policy(&self, source_id: &str) -> Option<SourcePolicy> {
        self.def(source_id).map(|def| def.policy)
    }

    #[cfg(test)]
    fn at(&self, step: &'static str) {
        let hook = self.pause.lock().ok().and_then(|mut slot| {
            if slot.as_ref().is_some_and(|(name, _)| *name == step) {
                slot.take()
            } else {
                None
            }
        });
        if let Some((_, run)) = hook {
            run();
        }
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_self)]
    const fn at(&self, _step: &'static str) {}

    fn def(&self, source_id: &str) -> Option<SourceDef> {
        self.policies.read().ok()?.get(source_id).cloned()
    }

    /// Whether any `moq` source is configured.
    #[must_use]
    pub fn has_sources(&self) -> bool {
        self.policies.read().is_ok_and(|p| !p.is_empty())
    }

    /// Add a `moq` source, or change its policy and static token (a live
    /// config edit), in one swap. A change applies to the next lease; a live
    /// session holds, even when only its token changed. A previous token is
    /// refused at once ([`TokenIssueReject::Changed`]).
    ///
    /// # Errors
    /// An empty token ([`InvalidSourceToken`]): nothing changes.
    pub fn set_source(
        &self,
        source_id: &str,
        policy: SourcePolicy,
        token: Option<&str>,
    ) -> Result<(), InvalidSourceToken> {
        if token.is_some_and(str::is_empty) {
            return Err(InvalidSourceToken);
        }
        let token = token.map(digest);
        let mut policies = self.policies.write().map_err(|_| InvalidSourceToken)?;
        let def = policies.entry(source_id.to_owned()).or_default();
        if let Some(old) = def.token
            && token.is_none_or(|new| !same_digest(&new, &old))
        {
            def.retired.push(old);
            if def.retired.len() > RETIRED_TOKENS {
                def.retired.remove(0);
            }
        }
        if let Some(new) = token {
            def.retired.retain(|old| !same_digest(old, &new));
        }
        def.policy = policy;
        def.token = token;
        Ok(())
    }

    /// Mint a lease for a bearer presented as `source_id`'s static token,
    /// checked against the same definition the lease is minted under.
    ///
    /// # Errors
    /// [`TokenIssueReject`].
    pub fn issue_with_token(
        &self,
        source_id: &str,
        token: &str,
        request: LeaseRequest,
    ) -> Result<IssuedLease, TokenIssueReject> {
        // Lock order: `policies`, then `inner`. The definition stays read-
        // locked until the lease is minted, so a removal cannot slip between
        // the check and the mint (it would leave a ticket for a source that
        // no longer exists, which a later source with the same id inherits).
        let policies = self
            .policies
            .read()
            .map_err(|_| TokenIssueReject::NotFound)?;
        let def = policies.get(source_id).ok_or(TokenIssueReject::NotFound)?;
        self.at("issue:defined");
        let presented = digest(token);
        match def.token {
            Some(current) if same_digest(&current, &presented) => self
                .issue_under(source_id, &def.policy, request)
                .map_err(TokenIssueReject::Lease),
            _ if def.retired.iter().any(|old| same_digest(old, &presented)) => {
                Err(TokenIssueReject::Changed)
            }
            Some(_) => Err(TokenIssueReject::Mismatch),
            None => Err(TokenIssueReject::NoToken),
        }
    }

    /// Check a bearer presented as `source_id`'s static token without
    /// minting anything (lease status and close).
    ///
    /// # Errors
    /// As [`Self::issue_with_token`], never `Lease`.
    pub fn check_token(&self, source_id: &str, token: &str) -> Result<(), TokenIssueReject> {
        let policies = self
            .policies
            .read()
            .map_err(|_| TokenIssueReject::NotFound)?;
        let def = policies.get(source_id).ok_or(TokenIssueReject::NotFound)?;
        let presented = digest(token);
        match def.token {
            Some(current) if same_digest(&current, &presented) => Ok(()),
            _ if def.retired.iter().any(|old| same_digest(old, &presented)) => {
                Err(TokenIssueReject::Changed)
            }
            Some(_) => Err(TokenIssueReject::Mismatch),
            None => Err(TokenIssueReject::NoToken),
        }
    }

    /// Remove a `moq` source (a live config edit): its sessions end with
    /// [`EndReason::SourceRemoved`], its tickets burn, its reservation goes.
    /// Routing or unrouting the source never calls this.
    ///
    /// One step: the definition stays write-locked until every lease and
    /// ticket of it has ended, so a re-add (or a lease) waits for the removal
    /// and a re-added id starts clean: no live slot, no reservation, no ticket.
    pub fn remove_source(&self, source_id: &str) {
        let Ok(mut policies) = self.policies.write() else {
            return;
        };
        if policies.remove(source_id).is_none() {
            return;
        }
        self.at("remove:undefined");
        let snapshot = self.end_all(source_id, EndReason::SourceRemoved);
        // Its lead and budget go with it (a re-added id starts at its own
        // configured lead). Each is a leaf lock, taken one at a time after
        // `inner` is released; the definition is still write-locked, so no
        // claim of it can recreate them meanwhile (its tickets are burnt).
        if let Ok(mut leads) = self.leads.write() {
            leads.remove(source_id);
        }
        if let Ok(mut budgets) = self.budgets.lock() {
            budgets.remove(source_id);
        }
        drop(policies);
        if let Some(snapshot) = snapshot {
            self.store.write(&snapshot);
        }
    }

    /// End every lease of `source_id` under the hub lock; returns the
    /// reservation snapshot to write once the caller's locks are released.
    fn end_all(&self, source_id: &str, reason: EndReason) -> Option<Snapshot> {
        let mut inner = self.inner.lock().ok()?;
        {
            let now = Instant::now();
            inner.tickets.retain(|_, t| t.source != source_id);
            if let Some(state) = inner.sources.get_mut(source_id) {
                state.reserved = None;
                if reason == EndReason::SourceRemoved && state.live.take().is_some() {
                    // The definition is gone: its session's slot goes with
                    // it, so a re-added id is never refused by the old one.
                    state.publisher = None;
                    self.live_sessions.fetch_sub(1, Ordering::AcqRel);
                }
                for lease in &mut state.leases {
                    lease.fence.fire(reason);
                    if !lease.claimed && lease.ended_at.is_none() {
                        lease.ended_at = Some(now);
                    }
                }
            }
        }
        Some(reservation_snapshot(&mut inner))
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

    /// Persist reservations to `path` and restore the ones it holds, so an
    /// engine restart keeps each source reserved for its publisher: a source
    /// that was live at the restart is reserved for [`RESERVATION_GRACE`]
    /// from now. Unknown sources and lapsed entries are ignored.
    pub fn set_reservation_file(&self, path: std::path::PathBuf) {
        // Without the secret the stored hashes match no one: restore nothing
        // rather than hold a source for an identity nobody can prove.
        let secret = load_or_create_secret(&path.with_extension("key"));
        if let (Some(secret), Ok(mut slot)) = (secret, self.secret.lock()) {
            *slot = secret;
        }
        let restored = secret.and_then(|_| {
            std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        });
        let (now, wall) = (Instant::now(), SystemTime::now());
        // Lock order: `policies` before `inner`.
        let policies = self.policies.read().ok();
        if let (Some(serde_json::Value::Object(map)), Some(policies), Ok(mut inner)) =
            (restored, policies.as_ref(), self.inner.lock())
        {
            for (source, entry) in map {
                if !policies.contains_key(&source) {
                    continue;
                }
                let Some(identity) = entry
                    .get("identity_hmac")
                    .and_then(|v| v.as_str())
                    .and_then(unhex)
                else {
                    continue;
                };
                // Clamped to the grace: a wall clock stepped back across the
                // restart, or an edited file, cannot hold a source longer.
                let left = match entry
                    .get("until_unix_ms")
                    .and_then(serde_json::Value::as_u64)
                {
                    Some(ms) => (SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
                        .duration_since(wall)
                        .unwrap_or(Duration::ZERO)
                        .min(RESERVATION_GRACE),
                    None => RESERVATION_GRACE,
                };
                if !left.is_zero() {
                    inner.sources.entry(source).or_default().reserved = Some(Reservation {
                        identity,
                        until: Some(now + left),
                        grant_id: entry
                            .get("grant_id")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned),
                    });
                }
            }
        }
        if let Ok(mut slot) = self.store.path.lock() {
            *slot = Some(path);
        }
        self.persist();
    }

    fn key_of(&self, identity: &str) -> IdentityKey {
        let secret = self.secret.lock().map_or([0; 32], |s| *s);
        identity_key(&secret, identity)
    }

    fn persist(&self) {
        let snapshot = match self.inner.lock() {
            Ok(mut inner) => reservation_snapshot(&mut inner),
            Err(_) => return,
        };
        self.store.write(&snapshot);
    }

    /// Seconds a refused publisher should wait before leasing again:
    /// `Conflict` → until the reservation lapses (30 s while the holder is
    /// live, its end unknown); `Capacity` → until the oldest pending ticket
    /// of the source expires. At least 1.
    #[must_use]
    pub fn retry_after(&self, source_id: &str, reject: LeaseReject) -> u64 {
        let Ok(inner) = self.inner.lock() else {
            return 5;
        };
        let secs = match reject {
            LeaseReject::Conflict => inner
                .sources
                .get(source_id)
                .and_then(|s| s.reserved.as_ref())
                .and_then(|r| r.left(Instant::now()))
                .map_or(30, |left| left.as_secs()),
            LeaseReject::Capacity => inner
                .tickets
                .values()
                .filter(|t| t.source == source_id)
                .map(|t| TICKET_TTL.saturating_sub(t.minted.elapsed()).as_secs())
                .min()
                .unwrap_or(5),
            LeaseReject::NotFound | LeaseReject::Forbidden => 5,
        };
        secs.max(1)
    }

    /// The live session of `source_id`: its lease id, generation and status
    /// (receiver evidence and probes). `None` while nothing is live.
    #[must_use]
    pub fn live(&self, source_id: &str) -> Option<(String, u64, Arc<IngestStatus>)> {
        let inner = self.inner.lock().ok()?;
        let state = inner.sources.get(source_id)?;
        let live = state.live.as_deref()?;
        let lease = state.leases.iter().find(|l| l.lease_id == live)?;
        Some((
            lease.lease_id.clone(),
            lease.generation,
            Arc::clone(&lease.status),
        ))
    }

    /// Operator end: stop the source's live session (as `OperatorEnded`), burn its
    /// pending tickets and drop its reservation. `false` for an unknown source.
    pub fn end_source(&self, source_id: &str) -> bool {
        let Ok(policies) = self.policies.read() else {
            return false;
        };
        if !policies.contains_key(source_id) {
            return false;
        }
        let snapshot = self.end_all(source_id, EndReason::OperatorEnded);
        drop(policies);
        if let Some(snapshot) = snapshot {
            self.store.write(&snapshot);
        }
        true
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
        // Lock order and reason: see `issue_with_token`.
        let policies = self.policies.read().map_err(|_| LeaseReject::NotFound)?;
        let def = policies.get(source_id).ok_or(LeaseReject::NotFound)?;
        self.issue_under(source_id, &def.policy, request)
    }

    fn issue_under(
        &self,
        source_id: &str,
        policy: &SourcePolicy,
        request: LeaseRequest,
    ) -> Result<IssuedLease, LeaseReject> {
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
        let identity = self.key_of(&request.identity);
        let state = inner.sources.entry(source_id.to_owned()).or_default();
        if let Some(live) = &state.live
            && let Some(lease) = state.leases.iter().find(|l| &l.lease_id == live)
            && lease.identity != identity
        {
            return Err(LeaseReject::Conflict);
        }
        if state
            .reserved
            .as_ref()
            .is_some_and(|r| r.holds_against(&identity, now))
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
            identity,
            grants,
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
    /// Same identity: any live session of it is ended `Superseded` (silently).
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
            // The ticket was burnt; only its own unclaimed lease ends, as a
            // plain close: no account revoke, and the source's live session
            // and reservation are untouched (a stale app config is not an
            // attack on the holder).
            if let Some(state) = inner.sources.get_mut(&entry.source)
                && let Some(lease) = state
                    .leases
                    .iter_mut()
                    .find(|l| l.lease_id == entry.lease_id)
            {
                lease.fence.fire(EndReason::Closed);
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
        // A minted ticket is good for its TTL; credential expiry after
        // minting does not refuse it (nor ever cut a live session).
        if state.leases[idx].fence.reason().is_some() {
            return Err(IngestClaimReject::Unauthorized);
        }
        let identity = state.leases[idx].identity;
        if state
            .reserved
            .as_ref()
            .is_some_and(|r| r.holds_against(&identity, now))
        {
            state.leases[idx].fence.fire(EndReason::Revoked);
            state.leases[idx].ended_at = Some(now);
            return Err(IngestClaimReject::Conflict);
        }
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
            old.fire(EndReason::Superseded);
        }
        let ring = Arc::new(IngestRing::default());
        let lease = &mut state.leases[idx];
        lease.claimed = true;
        lease.ring = Some(Arc::clone(&ring));
        state.live = Some(lease.lease_id.clone());
        state.publisher = None;
        state.reserved = Some(Reservation {
            identity,
            until: None,
            grant_id: state.leases[idx].grant_id.clone(),
        });
        let lease = &state.leases[idx];
        let claim = IngestClaim {
            hub: Arc::clone(&self.inner),
            store: Arc::clone(&self.store),
            live_sessions: Arc::clone(&self.live_sessions),
            finished: AtomicBool::new(false),
            handed: AtomicBool::new(false),
            source_id: source_id.to_owned(),
            lease_id: lease.lease_id.clone(),
            identity,
            grants: lease.grants,
            grant_id: lease.grant_id.clone(),
            fence: lease.fence.clone(),
            status: Arc::clone(&lease.status),
            tracks: Arc::new(TracksCell::default()),
            ring,
            budget: self.budget(source_id),
        };
        let snapshot = reservation_snapshot(&mut inner);
        drop(inner);
        self.store.write(&snapshot);
        Ok(claim)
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
        lease.fence.fire(EndReason::Stopped);
        if lease.ended_at.is_none() && !lease.claimed {
            lease.ended_at = Some(now);
        }
        // The publisher's explicit stop: its redial reservation goes too.
        let identity = lease.identity;
        if state
            .reserved
            .as_ref()
            .is_some_and(|r| r.identity == identity)
        {
            state.reserved = None;
        }
        let snapshot = reservation_snapshot(&mut inner);
        drop(inner);
        self.store.write(&snapshot);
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
        let now = Instant::now();
        let counters = lease.status.counters();
        let reserved_ms = state
            .reserved
            .as_ref()
            .filter(|r| ended && r.identity == lease.identity && r.active(now))
            .and_then(|r| r.left(now))
            .map(|left| u64::try_from(left.as_millis()).unwrap_or(u64::MAX));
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
            degraded: if ended { None } else { lease.status.degraded() },
            reserved_ms,
            lead_ms: u64::try_from(self.lead(source_id).as_millis()).unwrap_or(u64::MAX),
            audio_reanchors: counters.audio_reanchors,
            audio_late_discarded_ms: counters.audio_late_discarded_ms,
        })
    }

    /// Hand a taken publisher back (its decode rail stopped, e.g. the
    /// source was unrouted, while the session lives on): the next rail start
    /// picks the same session up without a redial. Refused (dropped) unless
    /// it is still the source's live session and nothing newer was handed.
    pub fn return_publisher(&self, source_id: &str, publisher: IngestPublisher) {
        if publisher.fence.reason().is_some() || publisher.ring.is_ended() {
            return;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let Some(state) = inner.sources.get_mut(source_id) else {
            return;
        };
        let live = state.live.clone();
        let same = state.leases.iter().any(|lease| {
            Some(&lease.lease_id) == live.as_ref()
                && lease
                    .ring
                    .as_ref()
                    .is_some_and(|ring| Arc::ptr_eq(ring, &publisher.ring))
        });
        if same && state.publisher.is_none() {
            state.publisher = Some(publisher);
        }
    }

    /// Set how far behind real time `source_id` is played (its picture and
    /// sound lead). Its running session's subscriptions follow at once:
    /// groups up to [`track_budget`] late are still waited for.
    /// The lead is clamped to [`LEAD_RANGE`].
    pub fn set_lead(&self, source_id: &str, lead: Duration) {
        let lead = lead.clamp(*LEAD_RANGE.start(), *LEAD_RANGE.end());
        if let Ok(mut leads) = self.leads.write() {
            leads.insert(source_id.to_owned(), lead);
        }
        let budget = track_budget(lead);
        if let Ok(mut budgets) = self.budgets.lock() {
            budgets
                .entry(source_id.to_owned())
                .or_insert_with(|| watch::channel(budget).0)
                .send_replace(budget);
        }
    }

    /// How far behind real time `source_id` is played ([`set_lead`]).
    ///
    /// [`set_lead`]: Self::set_lead
    #[must_use]
    pub fn lead(&self, source_id: &str) -> Duration {
        self.leads
            .read()
            .ok()
            .and_then(|leads| leads.get(source_id).copied())
            .unwrap_or(DEFAULT_LEAD)
    }

    /// The budget a session of `source_id` subscribes with, following live
    /// changes. It inserts on first read on purpose: a session that started
    /// at the default lead must follow a later [`set_lead`](Self::set_lead)
    /// through the same channel. Only [`claim`](Self::claim) calls it, for a
    /// ticket of a defined source; a removal burns those tickets before it
    /// drops the entry, so an undefined source is never inserted.
    fn budget(&self, source_id: &str) -> watch::Receiver<Duration> {
        self.budgets.lock().map_or_else(
            |_| watch::channel(track_budget(DEFAULT_LEAD)).1,
            |mut budgets| {
                budgets
                    .entry(source_id.to_owned())
                    .or_insert_with(|| watch::channel(track_budget(DEFAULT_LEAD)).0)
                    .subscribe()
            },
        )
    }

    /// Entries in the lead and budget maps (tests: removal leaves none).
    #[cfg(test)]
    fn per_source_entries(&self) -> (usize, usize) {
        (
            self.leads.read().map_or(0, |l| l.len()),
            self.budgets.lock().map_or(0, |b| b.len()),
        )
    }

    /// The decode loop takes the current publisher for `source_id`, once its
    /// catalog has been accepted. Once taken, the loop owns it until its ring ends
    /// (or hands it back, [`Self::return_publisher`]).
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

    /// Apply an accepted catalog: update the session's renditions and, the
    /// first time, hand the session to the decode loop.
    fn publish(&self, claim: &IngestClaim, tracks: Tracks) {
        claim.tracks.set(tracks);
        if claim.handed.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut inner) = self.inner.lock()
            && let Some(state) = inner.sources.get_mut(&claim.source_id)
            && state.live.as_deref() == Some(claim.lease_id.as_str())
        {
            claim.handed.store(true, Ordering::Release);
            state.publisher = Some(IngestPublisher {
                ring: Arc::clone(&claim.ring),
                tracks: Arc::clone(&claim.tracks),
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
        S: moq_net::web_transport_trait::Session + Clone,
        moq_tokio::transport::Session<S>: moq_net::transport::poll::Boxable,
        <moq_tokio::transport::Session<S> as moq_net::web_transport_trait::poll::Session>::SendStream:
            moq_net::web_transport_trait::MaybeSync,
        <moq_tokio::transport::Session<S> as moq_net::web_transport_trait::poll::Session>::RecvStream:
            moq_net::web_transport_trait::MaybeSync,
{
        let closer = session.clone();
        let close_first = move |code: u32, reason: &str| closer.close(code, reason);
        self.serve_with(
            claim,
            moq_tokio::transport::Session::new(session),
            versions,
            Some(&close_first),
        )
        .await;
    }

    /// Serve one claimed ingest session on the current runtime until it ends.
    ///
    /// Ends on: publisher close or transport loss, the fence (revoke /
    /// takeover / hostile refusal), hub shutdown, or a handshake over
    /// [`HANDSHAKE_TIMEOUT`]. Credential expiry never ends it. Loss, timeout
    /// and shutdown leave the source reserved for the same publisher.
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
        self.serve_with(claim, session, versions, None).await;
    }

    /// [`serve`](Self::serve), with the transport's own close: a policy
    /// end closes the transport session with the end's code BEFORE moq
    /// aborts. moq resets its streams first and closes the session after,
    /// and a publisher acting on a reset closes its side first, so it
    /// reported a bare local close instead of the refusal (and redialled a
    /// permanent refusal). With the close capsule queued first, the
    /// transport holds the later resets until the peer has read it.
    async fn serve_with<S>(
        self: Arc<Self>,
        claim: IngestClaim,
        session: S,
        versions: moq_net::Versions,
        close_first: Option<&TransportClose>,
    ) where
        S: moq_net::transport::poll::Boxable,
        S::SendStream: moq_net::web_transport_trait::MaybeSync,
        S::RecvStream: moq_net::web_transport_trait::MaybeSync,
    {
        let abort = |moq: &moq_net::Session, end: EndReason| {
            let err = match end.close_code() {
                Some(code) => moq_net::Error::App(code),
                None => moq_net::Error::Cancel,
            };
            if let Some(close) = close_first {
                let code = moq_net::SessionError::from(&err).to_code();
                close(code, &err.to_string());
            }
            moq.abort(err);
        };
        let mut cancel = claim.fence.subscribe();
        let mut shutdown = self.shutdown.subscribe();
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
        let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake);
        tokio::pin!(handshake);
        let (accepted, cancelled) = tokio::select! {
            v = &mut handshake => (v.ok().flatten(), false),
            _ = cancel.wait_for(Option::is_some) => (None, true),
            _ = shutdown.wait_for(|v| *v) => (None, false),
        };
        // Ended while the handshake ran (the publisher may already see its
        // side as up): finish the handshake, bounded, so the close carries
        // the end's code instead of a bare transport close.
        let accepted = if cancelled {
            tokio::time::timeout(Duration::from_secs(1), &mut handshake)
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
        } else {
            accepted
        };
        let Some((moq, driver)) = accepted else {
            tracing::info!(source = %claim.source_id, cancelled, "moq ingest handshake did not complete");
            self.finish(&claim);
            return;
        };
        if let Some(end) = claim.fence.reason() {
            let driver = tokio::spawn(moq_net::time::run(driver));
            abort(&moq, end);
            self.finish(&claim);
            close_on_wire(driver).await;
            return;
        }
        let driver = tokio::spawn(moq_net::time::run(driver));
        claim.status.connected.store(true, Ordering::Release);
        tracing::info!(source = %claim.source_id, lease = %claim.lease_id, "moq ingest session up");

        let reader = run_reader(&self, &claim, consumer);
        let end = tokio::select! {
            refusal = reader => refusal.map_or(EndReason::Closed, EndReason::Refused),
            _ = moq.closed() => EndReason::Closed,
            reason = cancel.wait_for(Option::is_some) => reason.ok().and_then(|r| *r).unwrap_or(EndReason::Closed),
            _ = shutdown.wait_for(|v| *v) => EndReason::Shutdown,
        };
        claim.fence.fire(end);
        let end = claim.fence.reason().unwrap_or(end);
        abort(&moq, end);
        tracing::info!(source = %claim.source_id, lease = %claim.lease_id, reason = end.as_str(), "moq ingest session ended");
        // The slot is free before the close is flushed: a refused phone
        // redialling in a loop never holds a slot through the wait.
        self.finish(&claim);
        close_on_wire(driver).await;
    }
}

/// The transport's own session close (code, reason).
type TransportClose = dyn Fn(u32, &str) + Send + Sync;

/// Let an abort reach the wire, bounded. `Session::abort` only records the
/// error: the driver task is what closes the transport with its code. Waiting
/// on `closed()` alone and then aborting the driver could drop the session
/// before the close was written, and the publisher saw a bare transport
/// close instead of the refusal (and would redial a permanent refusal).
async fn close_on_wire(mut driver: tokio::task::JoinHandle<moq_net::Error>) {
    if tokio::time::timeout(Duration::from_millis(500), &mut driver)
        .await
        .is_err()
    {
        driver.abort();
    }
}

/// A claimed ticket: the session's identity, grants, fence and ring.
pub struct IngestClaim {
    hub: Arc<Mutex<HubInner>>,
    store: Arc<ReservationStore>,
    live_sessions: Arc<AtomicUsize>,
    finished: AtomicBool,
    /// Handed to the decode loop (first accepted catalog).
    handed: AtomicBool,
    source_id: String,
    lease_id: String,
    identity: IdentityKey,
    grants: Grants,
    grant_id: Option<String>,
    fence: SessionFence,
    status: Arc<IngestStatus>,
    tracks: Arc<TracksCell>,
    ring: Arc<IngestRing>,
    /// The source's track budget, followed live.
    budget: watch::Receiver<Duration>,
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
            // Only an explicit stop frees the source; loss, an idle timeout
            // or an engine shutdown keep it for this publisher to redial.
            state.reserved = match self.fence.reason() {
                Some(reason) if reason.frees_source() => None,
                _ => Some(Reservation {
                    identity: self.identity,
                    until: Some(now + RESERVATION_GRACE),
                    grant_id: self.grant_id.clone(),
                }),
            };
            let snapshot = reservation_snapshot(&mut inner);
            drop(inner);
            self.store.write(&snapshot);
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
        let reasoned = self.reasoned_closer();
        Box::new(move || reasoned(EndReason::Revoked))
    }

    /// A sync, idempotent closer that ends this session with the given
    /// reason (an account seam that knows why: member removed, unlinked).
    ///
    /// A reason that frees the source also drops a redial reservation held
    /// under this session's grant (the session may already have ended).
    pub fn reasoned_closer(&self) -> Box<dyn FnOnce(EndReason) + Send> {
        let fence = self.fence.clone();
        let hub = Arc::clone(&self.hub);
        let store = Arc::clone(&self.store);
        let source_id = self.source_id.clone();
        let grant_id = self.grant_id.clone();
        Box::new(move |reason| {
            fence.fire(reason);
            if !reason.frees_source() || grant_id.is_none() {
                return;
            }
            let Ok(mut inner) = hub.lock() else {
                return;
            };
            let Some(state) = inner.sources.get_mut(&source_id) else {
                return;
            };
            // Only an ended session's grace hold; a live one is dropped by
            // its own teardown when the fence above ends it.
            if state
                .reserved
                .as_ref()
                .is_some_and(|r| r.until.is_some() && r.grant_id == grant_id)
            {
                state.reserved = None;
                let snapshot = reservation_snapshot(&mut inner);
                drop(inner);
                store.write(&snapshot);
            }
        })
    }

    /// End the session before it is served (e.g. `bind_session` refused).
    pub fn refuse(self) {
        self.fence.fire(EndReason::Revoked);
        self.finish();
    }

    /// Apply `tracks` as an accepted catalog does (the first call hands the
    /// ring to the decode loop; later calls are catalog updates): the
    /// transport-free seam for decode tests and probes.
    pub fn publish_tracks(&self, hub: &IngestHub, tracks: Tracks) {
        self.status.connected.store(true, Ordering::Release);
        hub.publish(self, tracks);
    }

    /// The ring units are pushed into (transport-free tests).
    #[must_use]
    pub fn ring(&self) -> &Arc<IngestRing> {
        &self.ring
    }

    /// The session's liveness and degradation record.
    #[must_use]
    pub fn status(&self) -> &Arc<IngestStatus> {
        &self.status
    }

    /// The session's stop signal.
    #[must_use]
    pub fn fence(&self) -> &SessionFence {
        &self.fence
    }

    /// Source id.
    #[must_use]
    pub fn source_id(&self) -> &str {
        &self.source_id
    }

    /// The lease this session claimed (the account leg key).
    #[must_use]
    pub fn lease_id(&self) -> &str {
        &self.lease_id
    }
}

/// Resolve the broadcast and follow its catalog, pumping the accepted tracks
/// into the ring. A catalog update swaps the pumps (a track dropped for heat
/// or a busy camera, a track back, a new coded size). Returns the hostile or
/// configuration refusal that ends the session, or `None` when the publisher
/// went away.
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
    let Ok(catalog_track) = broadcast.track("catalog.json") else {
        return Some(Refusal::BadCatalog);
    };
    // The catalog is latest-wins (each group a whole catalog): the default
    // max_age of zero, skipping a superseded one, is exactly right here.
    let Ok(mut catalogs) = catalog_track.subscribe(None).await else {
        return None;
    };
    let mut pumps = Pumps::default();
    let mut first = true;
    loop {
        let next_catalog = async {
            let wait = if first {
                Duration::from_secs(5)
            } else {
                Duration::MAX
            };
            match tokio::time::timeout(wait, catalogs.recv_group()).await {
                Err(_) => Err(Some(Refusal::BadCatalog)),
                Ok(Ok(Some(mut group))) => {
                    let Ok(Some(mut frame)) = group.next_frame().await else {
                        return Ok(None);
                    };
                    if usize::try_from(frame.size).unwrap_or(usize::MAX) > limits.max_catalog {
                        return Err(Some(Refusal::BadCatalog));
                    }
                    frame
                        .read_all()
                        .await
                        .map(Some)
                        .map_err(|_| Some(Refusal::BadCatalog))
                }
                Ok(_) => Err(None),
            }
        };
        tokio::select! {
            catalog = next_catalog => match catalog {
                Ok(Some(bytes)) => {
                    // The first catalog and every update are policy-checked
                    // alike: an update cannot smuggle an ungranted track.
                    let tracks = match select_tracks(&bytes, claim.grants, &limits) {
                        Ok(t) => t,
                        // A size or rate raised mid-session degrades: the
                        // decoder drops pictures over the cap (and marks it),
                        // sound and the broadcast go on. Refused at start.
                        Err(
                            refusal @ (Refusal::ResolutionTooHigh | Refusal::FrameRateTooHigh),
                        ) if !first => {
                            let uncapped = IngestLimits {
                                max_width: u32::MAX,
                                max_height: u32::MAX,
                                max_fps: u32::MAX,
                                ..limits
                            };
                            match select_tracks(&bytes, claim.grants, &uncapped) {
                                Ok(t) => {
                                    claim.status().mark_degraded(
                                        if refusal == Refusal::ResolutionTooHigh {
                                            Degradation::ResolutionTooHigh
                                        } else {
                                            Degradation::FrameRateTooHigh
                                        },
                                    );
                                    t
                                }
                                Err(other) => return Some(other),
                            }
                        }
                        Err(refusal) => return Some(refusal),
                    };
                    first = false;
                    pumps.apply(&broadcast, &tracks, claim, &limits);
                    hub.publish(claim, tracks);
                }
                Ok(None) => {}
                Err(end) => return end,
            },
            refusal = pumps.next_refusal() => return Some(refusal),
            update = announced.next() => match update {
                Some(update) if update.kind.is_active() && update.prefix.as_str() != claim.source_id => {
                    return Some(Refusal::WrongNamespace);
                }
                Some(_) => {}
                None => return None,
            },
        }
    }
}

/// The running track pumps of one session.
#[derive(Default)]
struct Pumps {
    video: Option<(String, tokio::task::JoinHandle<Option<Refusal>>)>,
    audio: Option<(String, tokio::task::JoinHandle<Option<Refusal>>)>,
}

impl Drop for Pumps {
    fn drop(&mut self) {
        for (_, handle) in [self.video.take(), self.audio.take()].into_iter().flatten() {
            handle.abort();
        }
    }
}

impl Pumps {
    fn apply(
        &mut self,
        broadcast: &moq_net::broadcast::Consumer,
        tracks: &Tracks,
        claim: &IngestClaim,
        limits: &IngestLimits,
    ) {
        let want_video = tracks.video.as_ref().map(|t| (t.name.clone(), t.inline));
        let want_audio = tracks.audio.as_ref().map(|t| t.name.clone());
        let spawn = |name: String, kind: UnitKind, annexb: bool, max: usize| {
            tokio::spawn(pump_track(
                broadcast.clone(),
                name,
                kind,
                annexb,
                max,
                Arc::clone(&claim.ring),
                Arc::clone(&claim.status),
                claim.budget.clone(),
            ))
        };
        let keep_video = matches!((&self.video, &want_video), (Some((have, _)), Some((want, _))) if have == want);
        if !keep_video {
            if let Some((_, old)) = self.video.take() {
                old.abort();
            }
            self.video = want_video.map(|(name, inline)| {
                let handle = spawn(
                    name.clone(),
                    UnitKind::Video,
                    inline,
                    limits.max_video_frame,
                );
                (name, handle)
            });
        }
        let keep_audio =
            matches!((&self.audio, &want_audio), (Some((have, _)), Some(want)) if have == want);
        if !keep_audio {
            if let Some((_, old)) = self.audio.take() {
                old.abort();
            }
            self.audio = want_audio.map(|name| {
                let handle = spawn(name.clone(), UnitKind::Audio, false, limits.max_audio_frame);
                (name, handle)
            });
        }
    }

    /// Resolves only with a pump's refusal. A pump whose track simply ended
    /// is dropped (the track may come back with a catalog update).
    async fn next_refusal(&mut self) -> Refusal {
        loop {
            let done = std::future::poll_fn(|cx| {
                for slot in [&mut self.video, &mut self.audio] {
                    if let Some((_, handle)) = slot
                        && let std::task::Poll::Ready(result) = std::pin::Pin::new(handle).poll(cx)
                    {
                        *slot = None;
                        return std::task::Poll::Ready(result.ok().flatten());
                    }
                }
                std::task::Poll::Pending
            })
            .await;
            if let Some(refusal) = done {
                return refusal;
            }
        }
    }
}

/// Counts oversized frames over a sliding [`FLOOD_WINDOW`]; past
/// [`FLOOD_OVERSIZE_FRAMES`] the peer is logged as flooding.
struct FloodGuard {
    start: Instant,
    count: u32,
}

impl FloodGuard {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            count: 0,
        }
    }

    /// Record one oversized frame; `true` exactly when the flood line is
    /// crossed in this window (log once).
    fn hit(&mut self) -> bool {
        if self.start.elapsed() > FLOOD_WINDOW {
            self.start = Instant::now();
            self.count = 0;
        }
        self.count += 1;
        self.count == FLOOD_OVERSIZE_FRAMES + 1
    }
}

/// How long a track waits for a group that is missing or stalled while
/// later groups are already here, beyond the picture/sound lead: a late
/// group inside the lead is still on time for the programme.
pub const REORDER_MARGIN: Duration = Duration::from_millis(100);

/// The default lead a live contribution is played behind (the audio placer's
/// `LIVE_LEAD`; see `multiview_audio::live_place`).
pub const DEFAULT_LEAD: Duration = Duration::from_millis(100);

/// The leads a source may be given (40 ms to 1 s).
pub const LEAD_RANGE: std::ops::RangeInclusive<Duration> =
    Duration::from_millis(40)..=Duration::from_millis(1000);

/// The per-track reorder budget for a source played `lead` behind real
/// time: how long later groups wait for a missing or stalled one.
#[must_use]
pub fn track_budget(lead: Duration) -> Duration {
    lead.saturating_add(REORDER_MARGIN)
}

/// The longest sender stall whose backlog is still delivered (the media
/// tracks' subscription `max_age`). moq measures `max_age` in presentation
/// time against the newest frame, so after a stall the whole backlog
/// arrives "old": a budget shorter than the stall drops it before our
/// reorder wait is ever consulted. Delivered audio too late for its slot
/// is the cushion's call (and is counted there), not the transport's.
pub const MAX_STALL_DELIVERED: Duration = Duration::from_secs(2);

/// The media tracks' subscription `max_age` for a reorder `budget`.
fn subscription_age(budget: Duration) -> Duration {
    budget.max(MAX_STALL_DELIVERED)
}

/// The QUIC connection-wide receive window of an ingest connection (the
/// endpoint's default, 16 MiB, stays for viewers). Bounds what one
/// publisher can have in flight towards this host; at 200 ms rtt it still
/// carries 8 MiB / 0.2 s ≈ 335 Mbit/s, far above any allowed rendition,
/// and a 2 MiB keyframe fits four times.
pub const INGEST_RECEIVE_WINDOW: std::num::NonZeroU32 =
    match std::num::NonZeroU32::new(8 * 1024 * 1024) {
        Some(window) => window,
        None => unreachable!(),
    };

/// Audio groups read at once (a burst after a stall is a few; a hostile
/// sender opening thousands is bounded: past it a new group is skipped and
/// counted). Audio frames are capped at `max_audio_frame` (16 KiB).
const MAX_OPEN_AUDIO_GROUPS: usize = 32;
/// Video groups read at once: a group is a GOP (0.5-2 s), so a 1 s burst
/// is one or two; a video frame may be 2 MiB, so fewer readers.
const MAX_OPEN_VIDEO_GROUPS: usize = 8;
/// Units per track waiting for an earlier group.
const MAX_HELD_UNITS: usize = 512;
/// The longest a session's first release waits for an earlier group than
/// the first one seen (streams of one burst arrive within milliseconds).
const START_HOLD: Duration = Duration::from_millis(30);
/// Bytes a session's video track may hold between the transport and the
/// ring: frames being read, queued to the sequencer, or waiting for an
/// earlier group. A reader takes a frame's bytes before reading it and the
/// unit gives them back when it reaches the ring, so this is a hard bound;
/// at it, readers wait (the transport's flow control then holds the
/// sender) and a head group that cannot complete is abandoned at the
/// budget, which frees its bytes. Fixed per session, so a flooding session
/// never takes bytes from another (`MAX_INGEST_SESSIONS` × this is the
/// aggregate). Two 2 MiB frames: a 1 s burst of a 4 Mbit/s phone is
/// 0.5 MiB.
const HELD_VIDEO_BYTES: usize = 4 * 1024 * 1024;
/// The same for audio: 256 KiB is over 10 s of 128 kbit/s Opus.
const HELD_AUDIO_BYTES: usize = 256 * 1024;
/// Reader -> sequencer channel depth (its bytes count in the held bound).
const GROUP_EVENTS: usize = 8;

/// A track's held-bytes budget: at least one frame of `max_frame`.
fn held_budget(kind: UnitKind, max_frame: usize) -> usize {
    let base = match kind {
        UnitKind::Video => HELD_VIDEO_BYTES,
        UnitKind::Audio => HELD_AUDIO_BYTES,
    };
    base.max(max_frame.saturating_add(8))
}

/// Bytes held by one unit, returned when it is released or dropped.
type HeldBytes = tokio::sync::OwnedSemaphorePermit;

/// Per-kind delivery counters: what arrived too old to use.
#[derive(Debug, Default)]
pub struct TrackLoss {
    groups_skipped: AtomicU64,
    units_skipped: AtomicU64,
}

/// A readout of [`TrackLoss`] (cumulative per session).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrackLossCounts {
    /// Groups abandoned as too old: missing or stalled past the budget
    /// (transport skip or our sequencer).
    pub groups_skipped: u64,
    /// Units (frames) inside those groups that never reached the ring.
    pub units_skipped: u64,
}

impl TrackLoss {
    fn skip(&self, groups: u64, units: u64) {
        self.groups_skipped.fetch_add(groups, Ordering::Relaxed);
        self.units_skipped.fetch_add(units, Ordering::Relaxed);
    }

    /// The counts so far.
    #[must_use]
    pub fn get(&self) -> TrackLossCounts {
        TrackLossCounts {
            groups_skipped: self.groups_skipped.load(Ordering::Relaxed),
            units_skipped: self.units_skipped.load(Ordering::Relaxed),
        }
    }
}

/// One event from a group reader.
enum GroupEvent {
    /// A decoded frame of group `seq`, with the bytes it holds.
    Unit(u64, u64, Bytes, HeldBytes),
    /// Group `seq` had an oversized frame: the rest of it is dropped.
    Oversize(u64),
    /// Group `seq` ended (finished, aborted or aged out).
    End(u64),
}

/// Read one group into `tx`. Bounded: frames over `max_frame` are not read,
/// and a frame is read only once its bytes fit in the track's `held` budget.
async fn read_group(
    mut group: moq_net::group::Consumer,
    max_frame: usize,
    held: Arc<tokio::sync::Semaphore>,
    tx: tokio::sync::mpsc::Sender<GroupEvent>,
) {
    let seq = group.sequence;
    loop {
        let Ok(Some(mut frame)) = group.next_frame().await else {
            break;
        };
        // The legacy container adds a varint (≤ 8 bytes) to the payload.
        if usize::try_from(frame.size).unwrap_or(usize::MAX) > max_frame.saturating_add(8) {
            let _ = tx.send(GroupEvent::Oversize(seq)).await;
            break;
        }
        let want = u32::try_from(frame.size).unwrap_or(u32::MAX).max(1);
        let Ok(permit) = Arc::clone(&held).acquire_many_owned(want).await else {
            break;
        };
        let Ok(wire) = frame.read_all().await else {
            break;
        };
        let Some((pts_us, data)) = decode_legacy_frame(wire) else {
            continue;
        };
        if tx
            .send(GroupEvent::Unit(seq, pts_us, data, permit))
            .await
            .is_err()
        {
            return;
        }
    }
    let _ = tx.send(GroupEvent::End(seq)).await;
}

/// A group the sequencer has seen.
struct Pending {
    units: VecDeque<(u64, Bytes, HeldBytes)>,
    ended: bool,
    oversize: bool,
    /// When the group was first seen.
    arrived: Instant,
    /// Its reader, aborted if the group is abandoned.
    reader: Option<tokio::task::AbortHandle>,
}

impl Pending {
    fn new() -> Self {
        Self {
            units: VecDeque::new(),
            ended: false,
            oversize: false,
            arrived: Instant::now(),
            reader: None,
        }
    }
}

/// Puts a track's groups back in sequence order. Groups are read in
/// parallel (a burst after a stall, or streams reordered on the link);
/// units go to the ring in sequence order. A group missing or stalled while
/// later groups wait is abandoned once the first group after it arrived
/// `budget` ago: inside the lead it is still on time, past it it is not.
/// Each abandoned group's reader is aborted, so stalled groups never hold
/// reader slots.
struct Sequencer {
    next: Option<u64>,
    groups: std::collections::BTreeMap<u64, Pending>,
    held: usize,
    /// When the first group arrived, until the start is committed. The
    /// first groups of a session arrive in any order (a burst written at
    /// once is as many parallel streams), so the start is the lowest group
    /// seen, not the first: group 0 starts at once (nothing precedes it), a
    /// later first group (a subscription joining mid-track) waits at most
    /// [`START_HOLD`] for earlier ones. Never the whole budget: the live
    /// placer anchors the first audio at the bus cursor plus its lead when
    /// it is decoded, so a longer hold would become a lasting A/V offset.
    starting: Option<Instant>,
    started: bool,
}

impl Sequencer {
    fn new() -> Self {
        Self {
            next: None,
            groups: std::collections::BTreeMap::new(),
            held: 0,
            starting: None,
            started: false,
        }
    }

    /// Whether `seq` is still wanted (not behind the release point).
    fn wants(&self, seq: u64) -> bool {
        !self.started || self.next.is_none_or(|next| seq >= next)
    }

    fn entry(&mut self, seq: u64) -> Option<&mut Pending> {
        if !self.wants(seq) {
            return None;
        }
        if self.next.is_none_or(|next| !self.started && seq < next) {
            self.next = Some(seq);
        }
        self.starting.get_or_insert_with(Instant::now);
        Some(self.groups.entry(seq).or_insert_with(Pending::new))
    }

    /// Commit the start once nothing earlier can still be expected (or the
    /// bounds are reached). Returns whether releasing may begin.
    fn start(&mut self, budget: Duration) -> bool {
        if self.started {
            return true;
        }
        let Some(next) = self.next else {
            return false;
        };
        let over = self.held > MAX_HELD_UNITS || self.groups.len() > MAX_OPEN_AUDIO_GROUPS;
        let hold = budget.min(START_HOLD);
        let waited = self.starting.is_some_and(|t| t.elapsed() >= hold);
        self.started = next == 0 || waited || over;
        self.started
    }

    /// When later groups started waiting on the head, if they are.
    fn waiting_since(&self) -> Option<Instant> {
        let next = self.next?;
        if self.groups.get(&next).is_some_and(|head| head.ended) {
            return None;
        }
        self.groups
            .range(next.saturating_add(1)..)
            .map(|(_, g)| g.arrived)
            .min()
    }

    /// Hand on everything releasable in order; abandon the head once the
    /// budget passed. Returns (units released, groups abandoned, units lost).
    fn release(
        &mut self,
        budget: Duration,
        mut out: impl FnMut(u64, Bytes, bool) -> bool,
    ) -> Option<(u64, u64)> {
        let (mut lost_groups, mut lost_units) = (0u64, 0u64);
        if !self.start(budget) {
            return self.next.map(|_| (0, 0));
        }
        loop {
            let next = self.next?;
            let head_done;
            if let Some(head) = self.groups.get_mut(&next) {
                let gap = std::mem::take(&mut head.oversize);
                while let Some((pts, data, bytes)) = head.units.pop_front() {
                    self.held = self.held.saturating_sub(1);
                    // The ring takes over the bound from here.
                    drop(bytes);
                    if !out(pts, data, gap) {
                        return None;
                    }
                }
                if gap {
                    out(0, Bytes::new(), true);
                }
                head_done = head.ended;
            } else {
                head_done = false;
            }
            if head_done {
                self.groups.remove(&next);
                self.next = Some(next.saturating_add(1));
                continue;
            }
            let Some(since) = self.waiting_since() else {
                return Some((lost_groups, lost_units));
            };
            let over = self.held > MAX_HELD_UNITS || self.groups.len() > MAX_OPEN_AUDIO_GROUPS;
            if since.elapsed() < budget && !over {
                return Some((lost_groups, lost_units));
            }
            // Abandon the head (missing, or stalled mid-group): resume at the
            // next group that is here.
            if let Some(head) = self.groups.remove(&next) {
                if let Some(reader) = &head.reader {
                    reader.abort();
                }
                self.held = self.held.saturating_sub(head.units.len());
                lost_units += u64::try_from(head.units.len()).unwrap_or(u64::MAX);
            }
            lost_groups += 1;
            let resume = self.groups.keys().next().copied().unwrap_or(next + 1);
            lost_groups += resume.saturating_sub(next).saturating_sub(1);
            self.next = Some(resume);
            out(0, Bytes::new(), true);
        }
    }

    /// When the head should be given up on, if it is blocking.
    fn deadline(&self, budget: Duration) -> Option<Instant> {
        if !self.started {
            return self.starting.map(|since| since + budget.min(START_HOLD));
        }
        self.waiting_since().map(|since| since + budget)
    }
}

/// Read one track into the ring. Runtime limits degrade: an oversized frame
/// is skipped unread (the ring flags a gap so video resyncs at the next
/// keyframe), timestamp jumps re-anchor, ring overflow drops the oldest.
/// Nothing here refuses: runtime media never ends a session.
///
/// The subscription's `max_age` is the source's budget (lead + margin), not
/// moq's default of zero, which abandons a group as soon as a newer one
/// lands: a sender stalled for half a second then bursting lost ~5 % of its
/// audio that way. Groups are read in parallel and released in sequence
/// order (see [`Sequencer`]), so reordering never reaches the decoder as a
/// backwards jump and a stalled group never holds later ones past the
/// budget. `budget` follows live changes of the source's lead.
#[allow(clippy::too_many_arguments)]
async fn pump_track(
    broadcast: moq_net::broadcast::Consumer,
    name: String,
    kind: UnitKind,
    annexb: bool,
    max_frame: usize,
    ring: Arc<IngestRing>,
    status: Arc<IngestStatus>,
    mut budget: watch::Receiver<Duration>,
) -> Option<Refusal> {
    let track = broadcast.track(&name).ok()?;
    let mut age = *budget.borrow_and_update();
    let subscription = moq_net::track::Subscription::default().with_max_age(subscription_age(age));
    let mut sub = track.subscribe(subscription).await.ok()?;
    let loss = status.loss(kind);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<GroupEvent>(GROUP_EVENTS);
    let max_open = match kind {
        UnitKind::Video => MAX_OPEN_VIDEO_GROUPS,
        UnitKind::Audio => MAX_OPEN_AUDIO_GROUPS,
    };
    let held = Arc::new(tokio::sync::Semaphore::new(held_budget(kind, max_frame)));
    let mut readers = tokio::task::JoinSet::new();
    let mut seq = Sequencer::new();
    let mut guard = TimestampGuard::default();
    let mut flood = FloodGuard::new();
    let mut first = true;
    let mut ended = false;
    loop {
        let wake = seq.deadline(age).map_or_else(
            || tokio::time::Instant::now() + Duration::from_secs(3600),
            tokio::time::Instant::from_std,
        );
        tokio::select! {
            group = sub.recv_group(), if !ended => match group {
                Ok(Some(group)) => {
                    if seq.wants(group.sequence) {
                        if readers.len() >= max_open {
                            // Bounded: never more readers than this.
                            loss.skip(1, 0);
                            continue;
                        }
                        let sequence = group.sequence;
                        let reader = readers.spawn(read_group(group, max_frame, Arc::clone(&held), tx.clone()));
                        if let Some(pending) = seq.entry(sequence) {
                            pending.reader = Some(reader);
                        }
                    } else {
                        // Behind what was already released: too late.
                        loss.skip(1, 0);
                    }
                }
                _ => ended = true,
            },
            Some(event) = rx.recv() => match event {
                GroupEvent::Unit(s, pts, data, bytes) => {
                    if let Some(pending) = seq.entry(s) {
                        pending.units.push_back((pts, data, bytes));
                        seq.held += 1;
                    } else {
                        loss.skip(0, 1);
                    }
                }
                GroupEvent::Oversize(s) => {
                    if flood.hit() {
                        tracing::warn!(track = %name, "moq oversize flood; frames skipped unread");
                    }
                    status.mark_degraded(Degradation::FrameTooLarge);
                    if let Some(pending) = seq.entry(s) {
                        pending.oversize = true;
                    }
                }
                GroupEvent::End(s) => {
                    if let Some(pending) = seq.entry(s) {
                        pending.ended = true;
                    }
                }
            },
            Some(_) = readers.join_next(), if !readers.is_empty() => {}
            () = tokio::time::sleep_until(wake) => {}
            Ok(()) = budget.changed() => {
                age = *budget.borrow_and_update();
                let _ = sub.update(
                    moq_net::track::Subscription::default().with_max_age(subscription_age(age)),
                );
            }
        }
        let released = seq.release(age, |pts_us, data, gap| {
            if gap {
                ring.mark_gap(kind);
                return true;
            }
            let jumped = guard.observe(pts_us);
            if jumped {
                status.mark_degraded(Degradation::TimestampJump);
            }
            let discontinuity = jumped || std::mem::take(&mut first);
            let keyframe = kind == UnitKind::Video && au_is_idr(&data, annexb);
            let before = ring.dropped();
            if !ring.try_push(IngestUnit {
                kind,
                data,
                pts_us,
                keyframe,
                discontinuity,
            }) {
                return false;
            }
            if ring.dropped() != before {
                status.mark_degraded(Degradation::Overflow);
            }
            true
        });
        let (groups, units) = released?;
        if groups > 0 {
            loss.skip(groups, units);
        }
        if ended && readers.is_empty() && rx.is_empty() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    /// The first groups of a session arrive in any order (a burst of
    /// groups written at once is as many parallel streams): until anything
    /// was released, an earlier group is still wanted, not "too late".
    #[test]
    fn a_sequencer_starts_at_the_lowest_group_of_a_reordered_start() {
        let held = Arc::new(tokio::sync::Semaphore::new(16));
        let mut seq = Sequencer::new();
        for s in [2u64, 0, 1] {
            assert!(seq.wants(s), "group {s} at the start is wanted");
            let pending = seq.entry(s).unwrap();
            pending
                .units
                .push_back((s, Bytes::new(), held.clone().try_acquire_owned().unwrap()));
            pending.ended = true;
        }
        let mut out = Vec::new();
        let lost = seq.release(Duration::from_secs(1), |pts, _, gap| {
            assert!(!gap);
            out.push(pts);
            true
        });
        assert_eq!(out, vec![0, 1, 2]);
        assert_eq!(lost, Some((0, 0)));
        // Once something was released, an earlier group is too late.
        assert!(!seq.wants(1));
    }

    /// A publisher that never sends group 0 (hostile or odd) cannot hold
    /// the start for ever: the open-groups bound commits it even with an
    /// endless budget. After the start, an abandoned gap never re-arms the
    /// start wait: later groups flow at once and an earlier one stays late.
    #[test]
    fn the_bounds_commit_a_start_without_group_zero_and_it_never_rewaits() {
        let held = Arc::new(tokio::sync::Semaphore::new(4096));
        let mut seq = Sequencer::new();
        let forever = Duration::from_secs(3600);
        let mut out = Vec::new();
        for s in 1..=u64::try_from(MAX_OPEN_AUDIO_GROUPS).unwrap() + 1 {
            let pending = seq.entry(s).unwrap();
            pending
                .units
                .push_back((s, Bytes::new(), held.clone().try_acquire_owned().unwrap()));
            pending.ended = true;
            seq.release(forever, |p, _, _| {
                out.push(p);
                true
            });
        }
        assert_eq!(out.first(), Some(&1), "the bound committed the start");
        assert_eq!(out.len(), MAX_OPEN_AUDIO_GROUPS + 1);
        // A gap (group 40 missing), then 41 is abandoned past the budget.
        let next = u64::try_from(MAX_OPEN_AUDIO_GROUPS).unwrap() + 2;
        let pending = seq.entry(next + 1).unwrap();
        pending.units.push_back((
            next + 1,
            Bytes::new(),
            held.clone().try_acquire_owned().unwrap(),
        ));
        pending.ended = true;
        let lost = seq.release(Duration::ZERO, |p, _, _| {
            out.push(p);
            true
        });
        assert_eq!(lost, Some((1, 0)), "the missing group is abandoned at once");
        assert_eq!(out.last(), Some(&(next + 1)));
        assert!(!seq.wants(next), "the abandoned group stays late");
        assert!(seq.deadline(forever).is_none(), "no start wait again");
    }

    /// A subscription joining mid-track (first group > 0) holds its first
    /// release briefly for an earlier group (never past [`START_HOLD`], so
    /// the hold cannot become an A/V offset), then starts at the lowest one
    /// seen.
    #[test]
    fn a_mid_track_start_waits_the_budget_for_earlier_groups() {
        let held = Arc::new(tokio::sync::Semaphore::new(16));
        let mut seq = Sequencer::new();
        let add = |seq: &mut Sequencer, s: u64| {
            let pending = seq.entry(s).unwrap();
            pending
                .units
                .push_back((s, Bytes::new(), held.clone().try_acquire_owned().unwrap()));
            pending.ended = true;
        };
        add(&mut seq, 7);
        let mut out = Vec::new();
        let long = Duration::from_secs(60);
        assert_eq!(
            seq.release(long, |p, _, _| {
                out.push(p);
                true
            }),
            Some((0, 0))
        );
        assert!(out.is_empty(), "held for an earlier group");
        let hold = seq.deadline(long).expect("the hold has a deadline");
        assert!(
            hold <= Instant::now() + START_HOLD,
            "the start hold is capped, not the budget"
        );
        add(&mut seq, 6);
        assert_eq!(
            seq.release(Duration::ZERO, |p, _, _| {
                out.push(p);
                true
            }),
            Some((0, 0))
        );
        assert_eq!(out, vec![6, 7]);
    }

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

    /// Security review 4d: a wrong-path CONNECT (a ticket for `cam` sent
    /// to `cam2`, e.g. a stale app config) burns the ticket and ends only
    /// that lease as `Closed`: never `Revoked` (no account side effect), and
    /// the live session and its reservation on `cam` are untouched.
    #[test]
    fn a_wrong_path_connect_burns_only_its_ticket() {
        let hub = IngestHub::new(HashMap::from([
            ("cam".to_owned(), SourcePolicy { audio: true }),
            ("cam2".to_owned(), SourcePolicy { audio: true }),
        ]));
        let live = hub.issue("cam", request("a")).unwrap();
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", live.ticket)))
            .unwrap();
        let stray = hub.issue("cam", request("a")).unwrap();
        let q = format!("ticket={}", stray.ticket);
        assert_eq!(
            hub.claim("cam2", Some(&q)).unwrap_err(),
            IngestClaimReject::Forbidden
        );
        let status = hub.status("cam", &stray.lease_id).unwrap();
        assert_eq!(status.state, LeaseState::Ended);
        assert_ne!(status.end_reason, Some(EndReason::Revoked), "no revoke");
        assert_eq!(claim.fence.reason(), None, "the live session continues");
        assert_eq!(
            hub.issue("cam", request("b")).unwrap_err(),
            LeaseReject::Conflict,
            "the reservation for a is kept"
        );
    }

    /// Item 6: the hub learns, changes and removes sources live. Removing
    /// a source ends its session with its own reason and frees it; an engine
    /// with no moq source at boot still has a hub to add one to.
    #[test]
    fn a_removed_source_forgets_its_lead_and_budget() {
        let hub = IngestHub::new(HashMap::new());
        hub.set_source("cam", SourcePolicy { audio: true }, None)
            .unwrap();
        hub.set_lead("cam", Duration::from_millis(600));
        let lease = hub.issue("cam", request("a")).unwrap();
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        assert_eq!(hub.per_source_entries(), (1, 1));
        hub.remove_source("cam");
        drop(claim);
        assert_eq!(hub.per_source_entries(), (0, 0), "nothing kept for it");
        // Re-added: the default, then its newly configured lead.
        hub.set_source("cam", SourcePolicy { audio: true }, None)
            .unwrap();
        assert_eq!(hub.lead("cam"), DEFAULT_LEAD);
        hub.set_lead("cam", Duration::from_millis(100));
        assert_eq!(hub.lead("cam"), Duration::from_millis(100));
        let lease = hub.issue("cam", request("a")).unwrap();
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        assert_eq!(
            *claim.budget.borrow(),
            track_budget(Duration::from_millis(100))
        );
        // Removing an id never defined leaves no entry either.
        hub.remove_source("ghost");
        assert_eq!(hub.per_source_entries(), (1, 1));
    }

    #[test]
    fn sources_are_added_changed_and_removed_live() {
        let hub = IngestHub::new(HashMap::new());
        assert!(!hub.has_sources());
        assert_eq!(
            hub.issue("cam", request("a")).unwrap_err(),
            LeaseReject::NotFound
        );
        hub.set_source("cam", SourcePolicy { audio: false }, None)
            .unwrap();
        assert!(hub.has_sources() && hub.policy("cam").is_some());
        let lease = hub.issue("cam", request("a")).unwrap();
        assert!(!lease.grants.mic, "the live-added policy is in force");
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        // A changed policy applies to the next lease; the live session holds.
        hub.set_source("cam", SourcePolicy { audio: true }, None)
            .unwrap();
        assert_eq!(claim.fence.reason(), None, "a policy change ends nothing");
        // Removal ends the session with its own reason and frees the source.
        hub.remove_source("cam");
        assert_eq!(claim.fence.reason(), Some(EndReason::SourceRemoved));
        assert!(EndReason::SourceRemoved.frees_source());
        drop(claim);
        assert_eq!(hub.live_sessions(), 0);
        assert!(!hub.has_sources());
        assert_eq!(
            hub.issue("cam", request("b")).unwrap_err(),
            LeaseReject::NotFound
        );
        // Re-added: free for anyone (no stale reservation).
        hub.set_source("cam", SourcePolicy { audio: true }, None)
            .unwrap();
        assert!(hub.issue("cam", request("b")).is_ok());
    }

    /// Item 6: a decode rail that stops (unrouted) hands the live session
    /// back for the next start; a superseded or ended one is refused.
    #[test]
    fn a_stopped_rail_returns_only_the_live_session() {
        let hub = hub();
        let (_, first) = claim_with(&hub, "phone");
        first.publish_tracks(&hub, Tracks::default());
        let taken = hub.take_publisher("cam").expect("handed");
        hub.return_publisher("cam", taken);
        let again = hub.take_publisher("cam").expect("handed back");
        // The same phone redials: the old publisher is stale now.
        let (_, second) = claim_with(&hub, "phone");
        second.publish_tracks(&hub, Tracks::default());
        let current = hub.take_publisher("cam").expect("new session handed");
        hub.return_publisher("cam", again);
        assert!(
            hub.take_publisher("cam").is_none(),
            "a stale session is refused"
        );
        hub.return_publisher("cam", current.clone());
        assert!(hub.take_publisher("cam").is_some());
        second.fence().fire(EndReason::Closed);
        hub.return_publisher("cam", current);
        assert!(
            hub.take_publisher("cam").is_none(),
            "an ended session is refused"
        );
        drop(first);
    }

    const TOKEN_A: &str = "source-token-aaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "source-token-bbbbbbbbbbbbbbbb";

    fn token_lease(hub: &IngestHub, token: &str) -> Result<IssuedLease, TokenIssueReject> {
        hub.issue_with_token("cam", token, request("token"))
    }

    /// Live token map (lead, item 6 security): a source added live with a
    /// token takes it at once; a rotation lets the new token in and refuses
    /// the old one for NEW leases with its own reason while a running
    /// session stays up; removing the token leaves only other credentials.
    #[test]
    fn a_live_token_is_added_rotated_and_removed() {
        let hub = IngestHub::new(HashMap::new());
        hub.set_source("cam", SourcePolicy { audio: true }, Some(TOKEN_A))
            .unwrap();
        let lease = token_lease(&hub, TOKEN_A).expect("the live-added token works");
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        assert_eq!(
            token_lease(&hub, "not-the-token-at-all-000").unwrap_err(),
            TokenIssueReject::Mismatch
        );

        hub.set_source("cam", SourcePolicy { audio: true }, Some(TOKEN_B))
            .unwrap();
        assert_eq!(claim.fence.reason(), None, "a token change ends no session");
        assert_eq!(
            token_lease(&hub, TOKEN_A).unwrap_err(),
            TokenIssueReject::Changed,
            "a redial with the old token is told the token changed"
        );
        assert!(
            token_lease(&hub, TOKEN_B).is_ok(),
            "the new token works at once"
        );

        hub.set_source("cam", SourcePolicy { audio: true }, None)
            .unwrap();
        assert_eq!(
            token_lease(&hub, TOKEN_B).unwrap_err(),
            TokenIssueReject::Changed
        );
        assert_eq!(
            token_lease(&hub, "not-the-token-at-all-000").unwrap_err(),
            TokenIssueReject::NoToken
        );
        assert!(
            hub.issue("cam", request("token")).is_ok(),
            "other credentials still work without a token"
        );
        hub.remove_source("cam");
        assert_eq!(claim.fence.reason(), Some(EndReason::SourceRemoved));
        assert_eq!(
            token_lease(&hub, TOKEN_B).unwrap_err(),
            TokenIssueReject::NotFound
        );
    }

    /// A refused update (an empty or short token) leaves the previous
    /// source definition and token in force.
    #[test]
    fn a_refused_token_update_keeps_the_old_one() {
        let hub = IngestHub::new(HashMap::new());
        hub.set_source("cam", SourcePolicy { audio: true }, Some(TOKEN_A))
            .unwrap();
        assert!(
            hub.set_source("cam", SourcePolicy { audio: false }, Some(""))
                .is_err()
        );
        let lease = token_lease(&hub, TOKEN_A).expect("old token still in force");
        assert!(lease.grants.mic, "old policy still in force");
    }

    /// A lease minted while the definition swaps sees ONE snapshot: the
    /// token it was checked against and the policy it was minted under come
    /// from the same definition, never one old and one new.
    #[test]
    fn a_lease_racing_a_swap_sees_one_definition() {
        let hub = Arc::new(IngestHub::new(HashMap::new()));
        hub.set_source("cam", SourcePolicy { audio: true }, Some(TOKEN_A))
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let (hub, stop) = (Arc::clone(&hub), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut a = false;
                while !stop.load(Ordering::Relaxed) {
                    // Token A always comes with audio; token B never does.
                    let (token, audio) = if a { (TOKEN_A, true) } else { (TOKEN_B, false) };
                    hub.set_source("cam", SourcePolicy { audio }, Some(token))
                        .unwrap();
                    a = !a;
                }
            })
        };
        let mut minted = 0;
        for _ in 0..20_000 {
            if let Ok(lease) = token_lease(&hub, TOKEN_A) {
                assert!(lease.grants.mic, "token A minted under B's policy");
                minted += 1;
                hub.release("cam", &lease.lease_id, lease.generation);
            }
        }
        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();
        assert!(minted > 0, "the race was exercised");
    }

    /// No token text in any debug rendering of the hub or a policy.
    #[test]
    fn the_token_is_never_rendered() {
        let hub = IngestHub::new(HashMap::new());
        hub.set_source("cam", SourcePolicy { audio: true }, Some(TOKEN_A))
            .unwrap();
        let shown = format!("{hub:?} {:?}", hub.policy("cam"));
        assert!(!shown.contains(TOKEN_A), "{shown}");
        assert!(!shown.contains("aaaaaaaa"), "{shown}");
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
        // The same installation's redial supersedes its half-open session
        // silently: no close code, not a person's decision.
        assert_eq!(claim_a.fence.reason(), Some(EndReason::Superseded));
        assert_eq!(EndReason::Superseded.close_code(), None);
        assert!(!EndReason::Superseded.needs_person());
        assert_eq!(hub.live_sessions(), 1, "the replacement inherits the slot");
        // The old session's teardown must not release the new one's slot.
        hub.finish(&claim_a);
        assert_eq!(hub.live_sessions(), 1);
        let status = hub.status("cam", &first.lease_id).unwrap();
        assert_eq!(status.state, LeaseState::Ended);
        assert_eq!(status.end_reason, Some(EndReason::Superseded));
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
        assert_eq!(claim.fence.reason(), Some(EndReason::Stopped));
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
        // Item 8b: `flip` is accepted and ignored (never refused, never
        // mirrored): phones send un-mirrored pixels and set it for their own
        // preview; the programme must show the scene the right way round.
        let flipped = format!(r#"{{"video":{{"renditions":{{{v}}},"flip":true}}}}"#);
        assert!(select_tracks(flipped.as_bytes(), both, &DEFAULT_LIMITS).is_ok());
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

    fn claim_with(hub: &IngestHub, identity: &str) -> (IssuedLease, IngestClaim) {
        let lease = hub.issue("cam", request(identity)).unwrap();
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        (lease, claim)
    }

    /// Owner rule: loss, an idle timeout or an engine shutdown leaves the
    /// source reserved for the same publisher; others get 409 until the
    /// grace passes or the publisher / an operator ends it explicitly.
    #[test]
    fn a_lost_session_keeps_the_source_reserved_for_its_publisher() {
        let hub = hub();
        let (_, claim) = claim_with(&hub, "phone");
        drop(claim); // transport loss: the session task ends with `Closed`
        assert_eq!(hub.live_sessions(), 0);
        assert_eq!(
            hub.issue("cam", request("other")).unwrap_err(),
            LeaseReject::Conflict,
            "another publisher cannot take a reserved source"
        );
        // The same publisher redials without operator action.
        let (lease, claim) = claim_with(&hub, "phone");
        assert_eq!(hub.live_sessions(), 1);
        // Its explicit stop frees the source.
        assert!(hub.release("cam", &lease.lease_id, lease.generation));
        drop(claim);
        let s = hub.status("cam", &lease.lease_id).unwrap();
        assert_eq!(s.end_reason, Some(EndReason::Stopped));
        assert_eq!(s.reserved_ms, None);
        let (_, claim) = claim_with(&hub, "other");
        // Lost again (now by "other"): reserved for "other"; an operator end
        // frees it at once.
        drop(claim);
        assert_eq!(
            hub.issue("cam", request("phone")).unwrap_err(),
            LeaseReject::Conflict
        );
        assert!(hub.end_source("cam"));
        claim_with(&hub, "phone");
    }

    #[test]
    fn a_lost_lease_status_reports_the_reservation() {
        let hub = hub();
        let (lease, claim) = claim_with(&hub, "phone");
        drop(claim);
        let s = hub.status("cam", &lease.lease_id).unwrap();
        assert_eq!(s.state, LeaseState::Ended);
        assert_eq!(s.end_reason, Some(EndReason::Closed));
        let left = s.reserved_ms.expect("reserved after loss");
        assert!(left > RESERVATION_GRACE.as_millis() as u64 - 5_000);
    }

    /// Owner rule: credential expiry never ends a live session, and a
    /// minted ticket stays good for its TTL even if the credential lapses.
    #[test]
    fn credential_expiry_does_not_end_or_refuse_a_session() {
        let hub = hub();
        let mut short = request("phone");
        short.expires_at = SystemTime::now() + Duration::from_millis(30);
        let lease = hub.issue("cam", short).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .expect("ticket still within its TTL");
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(claim.fence().reason(), None, "nothing cut the live session");
    }

    /// An engine restart keeps the reservation: the file written while live
    /// restores a reservation for the same identity on the next hub.
    #[test]
    fn reservations_survive_an_engine_restart() {
        let dir = std::env::temp_dir().join(format!("moq-res-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("reservations.json");
        let first = hub();
        first.set_reservation_file(file.clone());
        let (_, live) = claim_with(&first, "phone");
        // The engine dies with the session live: no clean teardown.
        std::mem::forget(live);
        let second = hub();
        second.set_reservation_file(file.clone());
        assert_eq!(
            second.issue("cam", request("other")).unwrap_err(),
            LeaseReject::Conflict
        );
        claim_with(&second, "phone");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Security delta review: snapshots are copied under the hub lock but
    /// written after it; a late, older snapshot must never overwrite a newer
    /// one (a stopped source coming back reserved after a restart).
    #[test]
    fn an_older_reservation_snapshot_never_overwrites_a_newer_one() {
        let dir = reservation_dir();
        let file = dir.join("reservations.json");
        let live_hub = hub();
        live_hub.set_reservation_file(file.clone());
        let (lease, claim) = claim_with(&live_hub, "phone");
        // Taken while live (held), but its writer is overtaken ...
        let held = live_hub
            .inner
            .lock()
            .map(|mut inner| reservation_snapshot(&mut inner))
            .unwrap();
        assert_eq!(held.entries.len(), 1);
        // ... by the user's stop, which drops the reservation and is written.
        assert!(live_hub.release("cam", &lease.lease_id, lease.generation));
        drop(claim);
        let after_stop = std::fs::read_to_string(&file).unwrap();
        assert!(!after_stop.contains("identity_hmac"), "{after_stop}");
        // The late writer finishes now: the file must keep the newer state.
        live_hub.store.write(&held);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            !text.contains("identity_hmac"),
            "a late older snapshot overwrote the newer file: {text}"
        );
        let restarted = hub();
        restarted.set_reservation_file(file);
        restarted
            .issue("cam", request("other"))
            .expect("not reserved");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn token_hub() -> Arc<IngestHub> {
        let hub = Arc::new(hub());
        hub.set_source("cam", SourcePolicy { audio: true }, Some(TOKEN_A))
            .unwrap();
        hub
    }

    /// Security delta 2a: a re-add plus a new lease that lands while a
    /// removal is in flight belongs to the NEW definition: it is never ended
    /// as `source_removed`.
    #[test]
    fn a_re_added_source_is_not_ended_by_the_removal_before_it() {
        let hub = token_hub();
        let racer = Arc::clone(&hub);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        *hub.pause.lock().unwrap() = Some((
            "remove:undefined",
            Box::new(move || {
                std::thread::spawn(move || {
                    racer
                        .set_source("cam", SourcePolicy { audio: true }, Some(TOKEN_B))
                        .unwrap();
                    let lease = racer
                        .issue_with_token("cam", TOKEN_B, request("phone"))
                        .unwrap();
                    let claim = racer
                        .claim("cam", Some(&format!("ticket={}", lease.ticket)))
                        .ok();
                    done_tx.send(claim).unwrap();
                });
                std::thread::sleep(Duration::from_millis(100));
            }),
        ));
        hub.remove_source("cam");
        let claim = done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("the new definition's lease claims");
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            claim.fence().reason(),
            None,
            "the re-added source's session was ended by the old removal"
        );
        assert!(hub.policy("cam").is_some());
    }

    /// Security delta 2b: a removal that lands between the definition check
    /// and the lease mint leaves no lease or ticket behind; a later source
    /// with the same id starts clean.
    #[test]
    fn a_removal_during_issue_leaves_no_ticket_behind() {
        let hub = token_hub();
        let remover = Arc::clone(&hub);
        let (gone_tx, gone_rx) = std::sync::mpsc::channel();
        *hub.pause.lock().unwrap() = Some((
            "issue:defined",
            Box::new(move || {
                std::thread::spawn(move || {
                    remover.remove_source("cam");
                    gone_tx.send(()).unwrap();
                });
                std::thread::sleep(Duration::from_millis(100));
            }),
        ));
        let issued = hub.issue_with_token("cam", TOKEN_A, request("phone"));
        gone_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // The same id comes back with another definition.
        hub.set_source("cam", SourcePolicy { audio: true }, Some(TOKEN_B))
            .unwrap();
        if let Ok(lease) = issued {
            assert!(
                hub.claim("cam", Some(&format!("ticket={}", lease.ticket)))
                    .is_err(),
                "a ticket minted for the removed definition claims the re-added source"
            );
        }
        claim_with(&hub, "other");
    }

    fn reservation_dir() -> std::path::PathBuf {
        // Under the crate's target dir, never /tmp (AGENTS.md).
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/moq-ingest-test")
            .join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Security review 4a: the file holds no identity in the clear, is
    /// private (0600), and a restored reservation grants nothing by itself:
    /// no ticket, no session, only a hold against other identities.
    #[test]
    fn the_reservation_file_is_private_and_grants_nothing() {
        let dir = reservation_dir();
        let file = dir.join("reservations.json");
        let first = hub();
        first.set_reservation_file(file.clone());
        let (_, live) = claim_with(&first, "phone-installation-7");
        std::mem::forget(live);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(
            !text.contains("phone-installation-7"),
            "no identity in the clear: {text}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "private file");
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp files left");

        let second = hub();
        second.set_reservation_file(file.clone());
        for query in [None, Some("ticket="), Some("ticket=phone-installation-7")] {
            assert_eq!(
                second.claim("cam", query).unwrap_err(),
                IngestClaimReject::Unauthorized,
                "a restored reservation is not a credential"
            );
        }
        assert!(second.live("cam").is_none());
        assert_eq!(
            second.issue("cam", request("other")).unwrap_err(),
            LeaseReject::Conflict
        );
        claim_with(&second, "phone-installation-7");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Security review 4b: a restored deadline is clamped to the grace (a
    /// wall clock stepped back, or a hand-edited file, cannot hold a source
    /// for days).
    #[test]
    fn a_restored_reservation_is_clamped_to_the_grace() {
        let dir = reservation_dir();
        let file = dir.join("reservations.json");
        let first = hub();
        first.set_reservation_file(file.clone());
        let (_, live) = claim_with(&first, "phone");
        drop(live); // lost: reserved for RESERVATION_GRACE
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let far = SystemTime::now() + Duration::from_secs(10 * 24 * 3600);
        let far_ms = far
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        json["cam"]["until_unix_ms"] = serde_json::json!(far_ms);
        std::fs::write(&file, serde_json::to_vec(&json).unwrap()).unwrap();
        let second = hub();
        second.set_reservation_file(file);
        let wait = second.retry_after("cam", LeaseReject::Conflict);
        assert!(
            wait <= RESERVATION_GRACE.as_secs(),
            "clamped to the grace: {wait} s"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Security review 4a: revoking the grant of a session that already
    /// ended (its source in redial grace) drops the reservation.
    #[test]
    fn revoking_an_ended_sessions_grant_drops_its_reservation() {
        let hub = hub();
        let mut req = request("phone");
        req.grant_id = Some("grant-1".into());
        let lease = hub.issue("cam", req).unwrap();
        let claim = hub
            .claim("cam", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        let closer = claim.reasoned_closer();
        drop(claim); // lost: reserved
        assert_eq!(
            hub.issue("cam", request("other")).unwrap_err(),
            LeaseReject::Conflict
        );
        closer(EndReason::MemberRemoved);
        assert!(
            hub.issue("cam", request("other")).is_ok(),
            "the revoked grant's reservation is gone"
        );
    }

    #[test]
    fn a_degradation_is_reported_while_live_and_the_ring_flags_a_gap() {
        let hub = hub();
        let (lease, claim) = claim_with(&hub, "phone");
        claim.status().mark_degraded(Degradation::FrameTooLarge);
        assert_eq!(
            hub.status("cam", &lease.lease_id).unwrap().degraded,
            Some(Degradation::FrameTooLarge)
        );
        claim.ring().mark_gap(UnitKind::Video);
        assert!(claim.ring().try_push(unit(UnitKind::Video, 10, 0)));
        assert!(claim.ring().pop().unwrap().discontinuity);
        assert_eq!(claim.ring().dropped(), 1);
    }

    #[test]
    fn a_catalog_update_bumps_the_tracks_version() {
        let cell = TracksCell::new(Tracks::default());
        let v = cell.version();
        cell.set(Tracks::default());
        assert_eq!(cell.version(), v, "unchanged is not an update");
        cell.set(Tracks {
            video: None,
            audio: Some(AudioTrack {
                name: "a".into(),
                codec: AudioCodec::Opus,
                sample_rate: 48_000,
                channels: 2,
            }),
        });
        assert_eq!(cell.version(), v + 1);
    }

    /// Stable reason codes: only a person's decisions say so, and each has
    /// its own close code (the app retries everything else for ever).
    #[test]
    fn human_decisions_have_distinct_codes() {
        let people = [
            (EndReason::TakenOver, "taken_over", close_code::TAKEN_OVER),
            (
                EndReason::OperatorEnded,
                "operator_ended",
                close_code::OPERATOR_ENDED,
            ),
            (
                EndReason::MemberRemoved,
                "member_removed",
                close_code::MEMBER_REMOVED,
            ),
            (
                EndReason::EngineUnlinked,
                "engine_unlinked",
                close_code::ENGINE_UNLINKED,
            ),
        ];
        let mut codes = std::collections::HashSet::new();
        for (reason, name, code) in people {
            assert!(reason.needs_person());
            assert_eq!(reason.as_str(), name);
            assert_eq!(reason.close_code(), Some(code));
            assert!(codes.insert(code));
        }
        for reason in [
            EndReason::Closed,
            EndReason::Superseded,
            EndReason::Stopped,
            EndReason::Revoked,
            EndReason::Expired,
            EndReason::Shutdown,
            EndReason::Refused(Refusal::BadCatalog),
        ] {
            assert!(!reason.needs_person(), "{reason:?}");
            assert!(reason.close_code().is_none_or(|c| !codes.contains(&c)));
        }
        let hub = hub();
        let (lease, claim) = claim_with(&hub, "phone");
        assert!(hub.end_source("cam"));
        assert_eq!(claim.fence().reason(), Some(EndReason::OperatorEnded));
        drop(claim);
        assert_eq!(
            hub.status("cam", &lease.lease_id).unwrap().reserved_ms,
            None,
            "an operator end frees the source"
        );
        let (_, claim) = claim_with(&hub, "other");
        (claim.reasoned_closer())(EndReason::MemberRemoved);
        assert_eq!(claim.fence().reason(), Some(EndReason::MemberRemoved));
    }

    #[test]
    fn retry_after_tracks_the_reservation() {
        let hub = hub();
        let (_, claim) = claim_with(&hub, "phone");
        assert_eq!(
            hub.retry_after("cam", LeaseReject::Conflict),
            30,
            "live holder"
        );
        drop(claim);
        let left = hub.retry_after("cam", LeaseReject::Conflict);
        assert!(left > RESERVATION_GRACE.as_secs() - 5 && left <= RESERVATION_GRACE.as_secs());
        assert!(hub.retry_after("cam", LeaseReject::Capacity) >= 1);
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
