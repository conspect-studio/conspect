//! The engine seam of cast outputs (ADR-0111): what the control plane can
//! ask the running engine about its `kind = "cast"` outputs.
//!
//! The engine implements [`CastEngine`] over lock-free state; every call
//! returns at once and never waits on the data plane (invariant #10). This
//! module has no engine dependency: ids are config ids.

use std::path::PathBuf;
use std::sync::Arc;

/// One cast output of the running engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastOutputStatus {
    /// The output's config id.
    pub id: String,
    /// The directory its stream files are in while a cast is active.
    pub dir: PathBuf,
    /// A cast stream is active on this output.
    pub active: bool,
    /// The master playlist and enough segments for a receiver to start are
    /// published.
    pub ready: bool,
    /// The generation in the names of the media files served now (#418
    /// review r7: the running packager's, else one no file carries; it only
    /// ever increases). Only files of this generation are served.
    pub generation: u64,
    /// Video segments published for this generation.
    pub video_segments: u64,
    /// Packets the output's sink did not receive since the run started.
    pub dropped_packets: u64,
    /// The last error, if any. An output whose directory is not usable
    /// carries the reason here and cannot be activated.
    pub last_error: Option<String>,
    /// The output is disabled for the run (its directory is unusable, or
    /// its stream files could not be removed): nothing of it is served and
    /// superseded grants never expire through it (#418 review r7).
    pub disabled: bool,
    /// Encoded picture width in pixels.
    pub width: u32,
    /// Encoded picture height in pixels.
    pub height: u32,
    /// Frame rate numerator.
    pub fps_num: u32,
    /// Frame rate denominator.
    pub fps_den: u32,
}

/// One pair of the run's outbound presentation epoch (ADR-0114 decision 2,
/// "Engine media time on each rung"): engine media time `E` (the output PTS
/// in microseconds, tick-derived, one timeline per run) and the wall time
/// the epoch maps it to, the same map that stamps `EXT-X-PROGRAM-DATE-TIME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CastClock {
    /// The epoch's step generation (changes when the epoch is stepped).
    pub epoch_generation: u64,
    /// Engine media time (µs).
    pub media_us: i64,
    /// Its wall time (µs since the Unix epoch).
    pub wall_unix_us: i64,
}

/// Why the engine refused a cast request.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CastEngineError {
    /// No engine run is publishing cast outputs.
    #[error("the engine is not running")]
    NotRunning,
    /// The running engine has no cast output with this id.
    #[error("no cast output {0:?} in the running engine")]
    UnknownOutput(String),
    /// The output exists but cannot be used; the text names the fix.
    #[error("{0}")]
    Unavailable(String),
}

/// The running engine's cast outputs. Every method is non-blocking.
pub trait CastEngine: Send + Sync {
    /// The cast outputs of the current run, in configured order; empty when
    /// no run is active.
    fn outputs(&self) -> Vec<CastOutputStatus>;

    /// Activate the output `id` and return the activation's generation.
    /// Idempotent while active (the running generation is returned and
    /// `preroll` is ignored). With `preroll` the stream starts with the
    /// output's buffered last seconds, so a full playlist window is
    /// published at once; without, it starts at the next keyframe.
    ///
    /// # Errors
    /// [`CastEngineError`] when there is no run, no such output, or the
    /// output cannot be used.
    fn activate(&self, id: &str, preroll: bool) -> Result<u64, CastEngineError>;

    /// Deactivate the output `id` (idempotent): the engine stops writing and
    /// removes the stream files.
    ///
    /// # Errors
    /// [`CastEngineError`] when there is no run or no such output.
    fn deactivate(&self, id: &str) -> Result<(), CastEngineError>;

    /// One epoch pair of output `id` at the wall time `wall_now_unix_ns`:
    /// `None` when the run has no validated epoch (nothing is invented), or
    /// no such output. A lock-free (or nanosecond-held) read of the cell the
    /// sampler writes at about 1 Hz: never waits on the data plane.
    fn clock(&self, id: &str, wall_now_unix_ns: i64) -> Option<CastClock> {
        let _ = (id, wall_now_unix_ns);
        None
    }

    /// The per-component content labels of output `id` in the current run
    /// (ADR-0114 decision 5.4): `None` when there is no run or no such
    /// output. A lock-free read.
    fn labels(&self, id: &str) -> Option<Arc<crate::cast_streams::identity::OutputLabels>> {
        let _ = id;
        None
    }

    /// The outputs of runs that ended since the last call, with their
    /// labels, and the count of those dropped by overflow (monotonic; see
    /// [`crate::cast_streams::identity::EndedRuns`]). Lock-free.
    fn take_ended(&self) -> (Vec<crate::cast_streams::identity::EndedOutput>, u64) {
        (Vec::new(), 0)
    }
}

/// A shared [`CastEngine`].
pub type SharedCastEngine = Arc<dyn CastEngine>;
