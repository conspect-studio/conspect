//! Cast streams (ADR-0111, design §3): the registry of scoped, short-lived
//! cast stream tokens that let a Cast device (which has no login) fetch one
//! cast output's HLS files at `/cast/<token>/<file>`.
//!
//! * A token is 256 bits from the OS CSPRNG, base64url, kept only as its
//!   SHA-256 digest ([`token`]); a lookup compares every digest in constant
//!   time, so neither the registry nor its `Debug` holds a usable token.
//! * Lifetime: `Pending` (created, no playlist fetched yet) expires
//!   [`PENDING_TTL`] after creation; `Live` expires [`IDLE_TTL`] after the
//!   last successful playlist fetch; nothing outlives [`MAX_LIFETIME`].
//!   `DELETE` revokes at once.
//! * Bounds: [`MAX_STREAMS`] tokens, [`MAX_STREAMS_PER_PRINCIPAL`] per key
//!   id; per-stream diagnostics are fixed-size (user agent cut to
//!   [`MAX_USER_AGENT`] characters, the last receiver report at most
//!   [`MAX_REPORT_BYTES`]); the creation limiter tracks at most
//!   [`MAX_LIMITED_PRINCIPALS`] principals.
//! * Output lifecycle: the first stream on a cast output activates it (the
//!   route does that); when the last one is gone the output lingers
//!   [`LINGER`] and [`CastStreams::sweep`] then names it so the caller
//!   deactivates it (and takes it back to Program when the cast API moved
//!   its feed).
//!
//! Isolation (invariant #10): one short `Mutex`, never held across an
//! `.await`; nothing here touches an engine channel.

pub mod identity;
pub mod ladder;
pub mod lifecycle;
pub(crate) mod reauth;
mod registry;
pub mod token;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use registry::Registry;
pub use registry::{Admitted, Claim, ClaimError, Ended, LadderError, ReportError, StreamView};
pub(crate) use registry::{Lapse, SinkMark};

/// A never-fetched token expires this long after creation.
pub const PENDING_TTL: Duration = Duration::from_secs(90);
/// A live token expires this long after its last successful playlist fetch.
pub const IDLE_TTL: Duration = Duration::from_secs(60);
/// No token outlives this.
pub const MAX_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
/// Live tokens across all principals.
pub const MAX_STREAMS: usize = 32;
/// Live tokens per principal (API key id).
pub const MAX_STREAMS_PER_PRINCIPAL: usize = 8;
/// An output whose last stream ended stays active this long.
pub const LINGER: Duration = Duration::from_secs(10);
/// Receiver user-agent characters kept.
pub const MAX_USER_AGENT: usize = 160;
/// Largest receiver report kept (bytes of JSON).
pub const MAX_REPORT_BYTES: usize = 2048;
/// One receiver report per stream per this interval.
pub const REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Stream creations per principal: burst.
pub const CREATE_BURST: u32 = 4;
/// Stream creations per principal: one more every this long.
pub const CREATE_REFILL: Duration = Duration::from_secs(1);
/// Principals the creation limiter tracks (oldest evicted first).
pub const MAX_LIMITED_PRINCIPALS: usize = 1024;
/// Server-side revocations remembered for their owner's `GET` (oldest
/// forgotten first; each also ages out after [`MAX_LIFETIME`]).
pub const MAX_REVOKED: usize = 2 * MAX_STREAMS;
/// Committed, unsettled feed changes remembered per output (oldest
/// forgotten first, which only narrows what its tokens are served).
pub const MAX_CARRY: usize = 8;
/// The least time a superseded feed's grants stay required, in ms (#418
/// review ABUSE-HISTORY-R4). A floor, never the expiry on its own: a
/// superseded grant set is forgotten only once this has elapsed AND its
/// output's sink provably replaced everything servable from that time
/// (`registry::SinkMark`: a new generation, an inactive output, or
/// [`RETIRE_SEGMENTS`] more video segments). A stalled sink therefore keeps
/// it, however long. 2 x 10 x 4 s = 80 s of retained media at the nominal
/// cadence, plus slack: 120 s.
pub const MEDIA_RETENTION_MS: u64 = 120_000;
/// The packager's playlist window (`multiview-cli` `cast_output::CAST_WINDOW`,
/// which this crate cannot name; pinned by value in
/// `retire_segments_match_the_packager_retention`).
pub const CAST_WINDOW: u64 = 10;
/// Video segments the packager publishes, after a mark, before every file
/// servable at that mark is gone: it lists `CAST_WINDOW` segments and keeps
/// the files of `2 * CAST_WINDOW` (`multiview_output::hls::cast`
/// `retire_old_files`: `on_disk.len() > window * 2` unlinks the oldest
/// segment with its audio and `.vtt` files, after each published video
/// segment), and one more covers the segment being written at the mark.
/// After that many, no `seg-*`/`sub*` file of the marked era is on disk and
/// no playlist lists one.
pub const RETIRE_SEGMENTS: u64 = 2 * CAST_WINDOW + 1;
/// Superseded-feed grant sets remembered per output (an overflow merges
/// into the oldest entry, never dropping a need early).
pub const MAX_HISTORY: usize = MAX_CARRY;
/// Distinct grants remembered across ALL of one output's superseded-feed
/// grant sets (#418 review INV418-FINAL-1). Past it the history collapses
/// to one undeterminable entry (`needs: None`: fails closed — new tokens are
/// refused and rechecks revoke) that keeps the latest retention and sink
/// mark, so it still expires normally.
pub const MAX_HISTORY_NEEDS: usize = 256;
/// Output authorization gates kept (one per cast output in practice).
pub const MAX_GATES: usize = 64;
/// Live push attachments per stream per rung (a renewal attaches the new
/// one before the oldest is fenced).
pub const MAX_PER_RUNG: usize = 2;
/// Live push attachments per stream, all rungs.
pub const MAX_ATTACHMENTS: usize = 4;
/// The background sweep period (a lazy sweep also runs on every API call).
pub const SWEEP_PERIOD: Duration = Duration::from_secs(5);

/// A wall clock in Unix milliseconds (injectable for tests).
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    })
}

/// How a stream's owner authenticated when it created the stream
/// (ABUSE-3): the re-authorization resolves the owner by this, never by
/// the shape of its recorded principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthOrigin {
    /// A native API key: always re-resolved from the key store; a key the
    /// store no longer holds fails closed.
    ApiKey,
    /// A validated JWT (its subject is not in the key store): the recorded
    /// principal, while JWT validation stays configured.
    Jwt,
    /// A connected app (#1072). It cannot own anything that outlives its
    /// request, so it never re-resolves: fails closed.
    ConnectedApp,
    /// The local admin of an auth-disabled run, while auth stays disabled.
    LocalAdmin,
}

/// A test-only interposition hook (see [`CastStreams::set_before_arm`]).
#[cfg(any(test, feature = "_test-seams"))]
pub type ArmHook = Arc<dyn Fn() + Send + Sync>;

/// A test-only pause of one media request (see
/// [`CastStreams::set_before_open`]): signal `.0` when paused, resume on `.1`.
#[cfg(any(test, feature = "_test-seams"))]
pub type OpenPause = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

/// What fetched the media of a stream (no token, no IP).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CastFetches {
    /// Successful playlist fetches.
    pub playlists: u64,
    /// Successful segment / init fetches.
    pub segments: u64,
    /// The last fetch (Unix ms), if any.
    pub last_unix_ms: Option<u64>,
    /// The last fetcher's `User-Agent` (at most 160 characters).
    pub user_agent: Option<String>,
    /// The last fetcher was a Cast device (`User-Agent` contains `CrKey`).
    pub cast_device: bool,
}

/// The last fetch of the receiver app (no IP).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReceiverFetch {
    /// When (Unix ms).
    pub unix_ms: u64,
    /// The fetcher's `User-Agent` (at most 160 characters).
    pub user_agent: Option<String>,
    /// The fetcher was a Cast device (`User-Agent` contains `CrKey`).
    pub cast_device: bool,
}

/// The last receiver report of a stream, as received.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ReceiverReport {
    /// When it arrived (Unix ms).
    pub received_unix_ms: u64,
    /// The report object the receiver posted (at most 2 KiB of JSON).
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub report: serde_json::Value,
}

/// A user agent as kept: at most [`MAX_USER_AGENT`] characters.
#[must_use]
pub fn bounded_user_agent(raw: Option<&str>) -> Option<String> {
    raw.map(|ua| ua.chars().take(MAX_USER_AGENT).collect())
}

/// The cast stream registry (installed in [`crate::AppState::cast_streams`]).
pub struct CastStreams {
    inner: Mutex<Registry>,
    clock: Clock,
    sweeper: std::sync::atomic::AtomicBool,
    /// The registered custom receiver app id (8 upper-case hex characters).
    app_id: Mutex<Option<String>>,
    /// The rungs `[cast] ladder` enables, best first (ADR-0114).
    ladder: Mutex<Vec<String>>,
    /// `[cast] android_tv`: web senders declare the Android TV receiver.
    android_tv: std::sync::atomic::AtomicBool,
    /// [`lifecycle::FEED_WAIT`] in milliseconds, shortened by tests.
    #[cfg(any(test, feature = "_test-seams"))]
    feed_wait_ms: std::sync::atomic::AtomicU64,
    #[cfg(any(test, feature = "_test-seams"))]
    before_arm: Mutex<Option<ArmHook>>,
    #[cfg(any(test, feature = "_test-seams"))]
    before_open: Mutex<Option<OpenPause>>,
}

impl std::fmt::Debug for CastStreams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("CastStreams")
            .field("streams", &inner.len())
            .finish_non_exhaustive()
    }
}

impl Default for CastStreams {
    fn default() -> Self {
        Self::new()
    }
}

impl CastStreams {
    /// An empty registry on the system clock.
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(system_clock())
    }

    /// An empty registry on `clock` (tests).
    #[must_use]
    pub fn with_clock(clock: Clock) -> Self {
        Self {
            inner: Mutex::new(Registry::default()),
            clock,
            sweeper: std::sync::atomic::AtomicBool::new(false),
            app_id: Mutex::new(None),
            ladder: Mutex::new(vec!["hls".to_owned()]),
            android_tv: std::sync::atomic::AtomicBool::new(false),
            #[cfg(any(test, feature = "_test-seams"))]
            feed_wait_ms: std::sync::atomic::AtomicU64::new(
                lifecycle::FEED_WAIT.as_secs().saturating_mul(1_000),
            ),
            #[cfg(any(test, feature = "_test-seams"))]
            before_arm: Mutex::new(None),
            #[cfg(any(test, feature = "_test-seams"))]
            before_open: Mutex::new(None),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Set the registered custom receiver app id (already validated).
    pub fn set_receiver_app_id(&self, app_id: Option<String>) {
        *self.app_id.lock().unwrap_or_else(PoisonError::into_inner) = app_id;
    }

    /// The registered custom receiver app id, if any.
    #[must_use]
    pub fn receiver_app_id(&self) -> Option<String> {
        self.app_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Set the rungs `[cast] ladder` enables, best first (already
    /// validated).
    pub fn set_ladder(&self, ladder: Vec<String>) {
        *self.ladder.lock().unwrap_or_else(PoisonError::into_inner) = ladder;
    }

    /// Set `[cast] android_tv`.
    pub fn set_android_tv(&self, on: bool) {
        self.android_tv
            .store(on, std::sync::atomic::Ordering::Release);
    }

    /// Whether `[cast] android_tv` is on.
    #[must_use]
    pub fn android_tv(&self) -> bool {
        self.android_tv.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The rungs `[cast] ladder` enables, best first.
    #[must_use]
    pub fn ladder(&self) -> Vec<String> {
        self.ladder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How long a stream creation waits for a feed without a picture.
    #[cfg(any(test, feature = "_test-seams"))]
    pub(crate) fn feed_wait(&self) -> Duration {
        Duration::from_millis(self.feed_wait_ms.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// How long a stream creation waits for a feed without a picture.
    #[cfg(not(any(test, feature = "_test-seams")))]
    #[allow(clippy::unused_self)] // Same signature as the test-seam build.
    pub(crate) const fn feed_wait(&self) -> Duration {
        lifecycle::FEED_WAIT
    }

    /// TEST SEAM: shorten (or restore) the wait for a feed's picture.
    #[cfg(any(test, feature = "_test-seams"))]
    pub fn set_feed_wait(&self, wait: Duration) {
        let ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
        self.feed_wait_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    /// TEST SEAM: run `hook` once, inside a stream creation, after its
    /// authorization snapshot of the output and before it arms the token
    /// (deterministic interleaving tests of ABUSE-1).
    #[cfg(any(test, feature = "_test-seams"))]
    pub fn set_before_arm(&self, hook: Option<ArmHook>) {
        *self
            .before_arm
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = hook;
    }

    #[cfg(any(test, feature = "_test-seams"))]
    pub(crate) fn run_before_arm(&self) {
        let hook = self
            .before_arm
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// The test seam is compiled out of production builds.
    #[cfg(not(any(test, feature = "_test-seams")))]
    #[allow(clippy::unused_self)] // Same signature as the test-seam build.
    pub(crate) const fn run_before_arm(&self) {}

    /// TEST SEAM: pause the next `/cast/<token>/…` media request after its
    /// authorization and before it opens the file (deterministic
    /// request-in-flight tests of ABUSE-1).
    #[cfg(any(test, feature = "_test-seams"))]
    pub fn set_before_open(&self, pause: Option<OpenPause>) {
        *self
            .before_open
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = pause;
    }

    #[cfg(any(test, feature = "_test-seams"))]
    pub(crate) async fn run_before_open(&self) {
        let pause = self
            .before_open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((paused, resume)) = pause {
            let _ = paused.send(());
            let _ = resume.await;
        }
    }

    /// The test seam is compiled out of production builds.
    #[cfg(not(any(test, feature = "_test-seams")))]
    #[allow(clippy::unused_self, clippy::unused_async)] // Same signature as the test-seam build.
    pub(crate) async fn run_before_open(&self) {}

    /// `true` exactly once: the caller starts the sweep task.
    pub(crate) fn claim_sweeper(&self) -> bool {
        !self.sweeper.swap(true, std::sync::atomic::Ordering::AcqRel)
    }

    /// Now, in Unix ms, on this registry's clock.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        (self.clock)()
    }
}

mod api;
pub(crate) use api::{Change, ChangeMode};
pub use api::{OwnedStream, SlotView};

#[cfg(test)]
mod tests;
