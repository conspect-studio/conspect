//! Actual background browser capture provider. No browser is started by default.
//! Only service-selected tools/templates enter this boundary; HTTP cannot submit HTML.
use serde::{Deserialize, Serialize};

/// Concurrent artifact streams allowed across all clients.
pub const ARTIFACT_STREAMS: usize = 2;

/// Windy terms version attached to this built-in template.
pub const WINDY_TERMS_VERSION: &str = "windy-2023-09-01";
/// Explicit bounded cleanup request for one authorized fill.
#[derive(Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CleanupRequest {
    /// Maximum number of candidates, from 1 through 32.
    pub limit: usize,
    /// Report only when true; false executes cleanup.
    pub dry_run: bool,
}

/// Object-scoped cleanup report; aggregate store quota is intentionally omitted.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CleanupView {
    /// Total artifact bytes scoped to the authorized fill.
    pub used_bytes: u64,
    /// Physical artifact files scoped to the authorized fill.
    pub used_files: usize,
    /// Candidates selected within the requested bounded operation.
    pub candidates: Vec<String>,
    /// Bytes reclaimable by this execution.
    pub reclaimable_bytes: u64,
    /// Items protected by safety fences.
    pub protected_count: usize,
    /// Whether cleanup executed rather than returned a dry-run report.
    pub executed: bool,
    /// Whether the caller should query state after an interrupted execution.
    pub uncertain: bool,
}

/// One authorized, bounded Windy view. Premium needs a verified Windy account.
#[derive(Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CaptureBody {
    /// Fill authorization object.
    pub fill_id: String,
    /// Optional existing media player; validated by the route when supplied.
    /// Standalone artifact capture needs none; no player-load is implied.
    #[serde(default)]
    pub target_player: Option<String>,
    /// Site parameters, never a URL or executable path.
    pub view: View,
    /// User acceptance checked against the current template version.
    pub terms: Terms,
    /// Explicitly allow bounded retention cleanup of this manual artifact. Defaults protected.
    #[serde(default)]
    pub disposable_preview: bool,
}
/// Site-specific bounded view.
#[derive(Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct View {
    /// Latitude.
    pub lat: f64,
    /// Longitude.
    pub lon: f64,
    /// Map zoom.
    pub zoom: u8,
    /// Catalog layer identifier; special layers are not supported.
    pub overlay: String,
    /// Catalog model identifier; omitted for radar and satellite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Requested history window, in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_minutes: Option<u32>,
    /// Requested forecast window, in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast_minutes: Option<u32>,
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Capture cadence.
    pub fps: u32,
    /// Capture frame count.
    pub frames: u32,
    /// Explicitly use the public unauthenticated page. Default requests Premium.
    #[serde(default)]
    pub public: bool,
    /// `steps` iterates observed or forecast timestamps (default for radar/satellite);
    /// `realtime` records `frames` wall-clock screenshots (default otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureMode>,
    /// Steps-mode per-step duration rule (default `equal`).
    #[serde(default)]
    pub timing: StepTiming,
    /// Steps-mode per-step duration in ms, 100 through 5000 (default 600).
    #[serde(default = "default_frame_ms")]
    pub frame_ms: u32,
    /// Steps-mode hold of the newest step in ms, 0 through 10000 (default 1000).
    #[serde(default = "default_end_hold_ms")]
    pub end_hold_ms: u32,
    /// Steps-mode count of most recent radar steps, 2 through 48 (default 12).
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
}
const fn default_frame_ms() -> u32 {
    multiview_webengine::capture::DEFAULT_FRAME_MS
}
const fn default_end_hold_ms() -> u32 {
    multiview_webengine::capture::DEFAULT_END_HOLD_MS
}
const fn default_max_steps() -> u32 {
    multiview_webengine::capture::DEFAULT_MAX_STEPS
}
/// How the page animation becomes frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    /// One screenshot per radar timestamp; identical consecutive steps dropped.
    Steps,
    /// Wall-clock screenshots `1000/fps` ms apart.
    Realtime,
}
/// Steps-mode duration rule.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum StepTiming {
    /// Every step lasts `frame_ms`.
    #[default]
    Equal,
    /// Proportional to the real gap between radar timestamps, mean `frame_ms`,
    /// clamped to `[frame_ms/4, frame_ms*4]`.
    Proportional,
}
impl View {
    /// The engine capture options this view requests.
    #[must_use]
    pub fn capture_options(&self) -> multiview_webengine::capture::CaptureOptions {
        use multiview_webengine::capture as c;
        c::CaptureOptions {
            mode: self.capture.map(|m| match m {
                CaptureMode::Steps => c::CaptureMode::Steps,
                CaptureMode::Realtime => c::CaptureMode::Realtime,
            }),
            timing: match self.timing {
                StepTiming::Equal => c::StepTiming::Equal,
                StepTiming::Proportional => c::StepTiming::Proportional,
            },
            frame_ms: self.frame_ms,
            end_hold_ms: self.end_hold_ms,
            max_steps: self.max_steps,
        }
    }
}
/// Explicit versioned site-terms acceptance.
#[derive(Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Terms {
    /// Must be true.
    pub accepted: bool,
    /// Must match the built-in template version.
    pub version: String,
}
/// One base64 JPEG preview frame from the capture's existing screenshots.
#[derive(Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PreviewFrame {
    /// Base64-encoded JPEG image bytes.
    pub image_base64: String,
    /// Duration represented by this thumbnail, in milliseconds.
    pub duration_ms: u32,
    /// Radar step timestamp, when applicable.
    pub radar_timestamp_ms: Option<u64>,
    /// Weather validity time, distinct from capture and playback time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weather_timestamp_ms: Option<u64>,
}
/// Owner-scoped transient preview. Never persisted with artifact metadata.
#[derive(Clone, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CapturePreview {
    /// Validated catalog model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Requested history window in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_minutes: Option<u32>,
    /// Requested forecast window in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast_minutes: Option<u32>,
    /// Oldest retained weather timestamp in epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weather_start_ms: Option<u64>,
    /// Newest retained weather timestamp in epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weather_end_ms: Option<u64>,
    /// Number of retained future weather steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast_steps: Option<u32>,

    /// Exact capture job identity.
    pub job_id: u64,
    /// Authorized fill identity.
    pub fill_id: String,
    /// Ordered, sampled frames from the completed capture.
    pub frames: Vec<PreviewFrame>,
}

/// Owner-scoped recording metadata. No path, credentials or owner identity.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecordingView {
    /// Validated catalog model identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Requested history window in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_minutes: Option<u32>,
    /// Requested forecast window in minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast_minutes: Option<u32>,
    /// Oldest retained weather timestamp in epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weather_start_ms: Option<u64>,
    /// Newest retained weather timestamp in epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weather_end_ms: Option<u64>,
    /// Number of retained future weather steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forecast_steps: Option<u32>,

    /// Immutable recording identity.
    pub artifact_id: String,
    /// Encoded file size in bytes.
    pub bytes: u64,
    /// Capture start time, Unix epoch milliseconds.
    pub started_at_ms: u64,
    /// Validated producer completion time, Unix epoch milliseconds.
    pub finished_at_ms: u64,
    /// Requested Windy overlay.
    pub overlay: String,
    /// Requested center latitude in degrees.
    pub lat: f64,
    /// Requested center longitude in degrees.
    pub lon: f64,
    /// Requested integer map zoom.
    pub zoom: u8,
    /// Capture width in pixels.
    pub width: u32,
    /// Capture height in pixels.
    pub height: u32,
    /// Whether Premium authentication was required.
    pub premium_requested: bool,
    /// Effective capture mode.
    pub mode: String,
    /// Screenshot frames written to encoder input.
    pub input_frames: u32,
    /// Frames validated in encoded output.
    pub encoded_frames: u32,
    /// Exact output frame rate numerator.
    pub output_fps_num: u32,
    /// Exact output frame rate denominator.
    pub output_fps_den: u32,
    /// Distinct steps retained by the producer in step mode.
    pub steps_kept: Option<u8>,
    /// Oldest retained Windy radar timestamp, Unix epoch milliseconds.
    pub radar_start_ms: Option<u64>,
    /// Newest retained Windy radar timestamp, Unix epoch milliseconds.
    pub radar_end_ms: Option<u64>,
    /// Step duration selection rule.
    pub timing: String,
    /// Requested per-step duration in milliseconds.
    pub frame_ms: u32,
    /// Requested newest-step hold in milliseconds.
    pub end_hold_ms: u32,
    /// Actual newest-step hold frame count.
    pub hold_frames: u32,
}
/// Public job status projection with no URL, credentials, document or disk path.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct JobView {
    /// Stable opaque job number.
    pub job_id: u64,
    /// Authorized fill identity.
    pub fill_id: String,
    /// Queued, running, succeeded, failed, cancelled or uncertain.
    pub state: &'static str,
    /// Present only after the immutable artifact is committed.
    pub artifact_id: Option<String>,
    /// Safe failure class. Never includes producer logs or paths.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<&'static str>,
    /// Estimated producer resources; GPU remains unknown.
    pub resources: Option<serde_json::Value>,
}
/// A fresh or replayed admission.
pub struct Admission {
    /// Job number.
    pub job_id: u64,
    /// True only for the first use of the idempotency key (audit once).
    pub fresh: bool,
}
/// Cancel result mapped by the route.
#[derive(Debug, PartialEq, Eq)]
pub struct CancelResult {
    /// True only for the first accepted use of the key.
    pub fresh: bool,
}
/// Last Windy Premium login-check verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum WindyVerdict {
    /// Logged in with a Premium subscription.
    Premium,
    /// Windy refused the email/password ("Login failed. Invalid email or password").
    Rejected,
    /// Logged in, but the account has no Premium subscription.
    NotPremium,
    /// The check could not complete (network, site change, timeout, tools).
    Unavailable,
}
/// Secret-free Windy account status. The email and password are write-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WindyAccountView {
    /// A credential is stored (encrypted at rest).
    pub set: bool,
    /// RFC 3339 time of the last login check of the current credential.
    pub last_verified_at: Option<String>,
    /// Verdict of the last login check of the current credential.
    pub result: Option<WindyVerdict>,
    /// Premium capture is enabled (the current credential passed its check).
    pub premium_available: bool,
    /// A login check is running.
    pub verifying: bool,
}
/// Write-only Windy account input; never echoed, logged or audited.
#[derive(Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct WindyAccountBody {
    /// Windy account email.
    pub email: String,
    /// Windy account password.
    pub password: String,
}
impl std::fmt::Debug for WindyAccountBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WindyAccountBody([REDACTED])")
    }
}
/// Result of `POST /integrations/windy/verify`.
#[derive(Clone, Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WindyVerifyResult {
    /// This check's verdict.
    pub result: WindyVerdict,
    /// Status after the check.
    pub account: WindyAccountView,
}
#[cfg(unix)]
mod provider;
#[cfg(unix)]
pub mod windy_account;
#[cfg(unix)]
pub use multiview_webengine::artifact::Lease as ArtifactLease;
#[cfg(unix)]
pub use provider::Provider;
#[cfg(not(unix))]
mod provider_unavailable;
#[cfg(not(unix))]
pub use provider_unavailable::{ArtifactLease, Provider};
