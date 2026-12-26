//! # multiview-config
//!
//! Config & template schema (serde), validation, and config-as-code
//! import/export for the Multiview engine.
//!
//! This crate parses the authored TOML (and the canonical JSON wire form)
//! described in `docs/templates/layout-and-config.md`, solves CSS-grid layouts
//! into normalized rectangles, and validates the document's semantic
//! invariants before it ever reaches the engine. It is pure Rust with no native
//! dependencies — it builds in the GPU-free CI baseline.
//!
//! ## Pipeline
//!
//! ```text
//! TOML/JSON ──load──▶ MultiviewConfig ──validate──▶ solve_layout ──▶ multiview_core::layout::Layout
//! ```
//!
//! - [`MultiviewConfig::load_from_toml`] / [`MultiviewConfig::load_from_json`] parse a
//!   document (rejecting a float `fps`, malformed track, etc. at parse time).
//! - [`MultiviewConfig::validate`] enforces the semantic invariants: unique ids,
//!   every `cells.source.input_id` resolves to a declared source, every grid
//!   `area` exists, the cadence is usable, and the **solved** geometry passes
//!   [`multiview_core::layout::Layout::validate`].
//! - [`MultiviewConfig::solve_layout`] flattens the document into a validated
//!   [`multiview_core::layout::Layout`] (canvas + normalized cells) for the engine.
//!
//! All unions are internally tagged by `kind` (never `untagged`) per ADR-0010.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod admission;
pub mod api;
pub mod audio;
pub mod cast;
pub mod cast_dir;
pub mod catalogues;
pub mod device;
pub mod diff;
pub mod discovery;
pub mod error;
pub mod failover;
pub mod graphics;
pub mod grid;
pub mod iptv;
pub mod layout_doc;
pub mod limits;
pub mod media;
pub mod media_fill;
pub mod merge;
pub mod multicast;
pub mod network_diagnostics;
pub mod network_tls;
pub mod origin;
pub mod output_format;
pub mod placement;
pub mod playback;
pub mod probe;
pub mod program;
pub mod recording;
pub mod rendition;
pub mod routing;
pub mod salvo;
pub mod schema;
pub mod switcher;
pub mod sync_group;
pub mod tally;
pub mod timer;
pub mod timing;
pub mod tls;
pub mod wall;
pub mod weather;
pub mod webrtc;

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use multiview_core::layout::{
    Canvas as CoreCanvas, Cell as CoreCell, FitMode, Layout as CoreLayout,
};
use multiview_core::stream::StreamKind as CoreStreamKind;

pub use admission::{
    boot_admission, outputs_carry_program, program_canvas, BootAdmissionError, ProgramCanvas,
    SwitcherCanvasRefusal, PROGRAM_CELL_SUFFIX,
};
pub use api::{ApiConfig, ApiKeyConfig, ApiKeyRole};
use audio::PROGRAM_TRACK as PROGRAM_TRACK_NAME;
pub use audio::{
    diff_track_changes, propagate_routing_change, propagate_routing_feed_change, AudioChannels,
    AudioRoute, AudioRouting, OutputAudio, OutputAudioCapability, OutputAudioMode,
    OutputAudioUpdate, OutputFeedAudioUpdate, TrackCapacity, TrackDelivery, PROGRAM_TRACK,
};
pub use catalogues::{CataloguesConfig, IptvOrgConfig};
pub use device::{Device, DeviceAuth, DeviceDisplay, DeviceDriver, DisplayAssign, ReconnectPolicy};
pub use diff::{ConfigDiff, OverlayChange, SourceChange};
pub use discovery::DiscoveryConfig;
pub use error::ConfigError;
pub use failover::{default_failover_slate, FailoverSlate};
pub use graphics::{
    DataKind, DataProviderKind, GraphicsBus, GraphicsChannel, GraphicsConfig, GraphicsDataSource,
    GraphicsItem, GraphicsStyle, TemplateSpec, Transition, TransitionKind,
};
pub use iptv::{
    IptvConfig, IptvEntry, IptvEntryKind, DEFAULT_GUIDE_REFRESH_MINUTES, MAX_GUIDE_REFRESH_MINUTES,
    MAX_IPTV_ENTRIES, MIN_GUIDE_REFRESH_MINUTES,
};
pub use layout_doc::{LayoutAudio, LayoutCanvas, LayoutDocument, LayoutOverlays};
pub use media::{
    frames_for_ms, EofPolicy, MediaAsset, MediaAssetKind, MediaLibrary, MediaPlayer,
    MediaPlayerAudio,
};
pub use media_fill::{
    CaptureMode, DuringRefresh, FillRefresh, FrameTiming, MediaFill, MediaFillKind, ParamValue,
    SlotStorage, TemplateConstraints, TermsAcceptance, ViewBackground, WebCaptureView,
};
pub use merge::{merge_file_edit, removed_accepted_items};
pub use multicast::{
    classify, MulticastClass, MulticastGroup, MulticastIface, PacketCount, RejectReason,
    RejectedGroup,
};
pub use network_diagnostics::NetworkDiagnosticsConfig;
pub use network_tls::{
    AcmeChallenge, CertificateAuthority, DnsConfirm, DnsProviderConfig, IceTcpConfig,
    NetworkConfig, NetworkMode, NetworkQuicConfig, NetworkTlsConfig, NetworkUdpConfig,
    TrustedProxy,
};
pub use origin::{Origin, OriginParseError};
pub use output_format::{
    is_output_rate, output_rate, validate_output_format, validate_subtitle_sources, Anchor,
    AudioSlot, CodecFamily, OutputFit, OutputFitMode, OutputFormat, OutputSlots, Scan,
    SlotCapability, SubtitleFormat, SubtitleSlot, VideoSlot, MAX_AUDIO_SLOT_NAME_LEN,
    MAX_CAST_AUDIO_RENDITIONS, MAX_OUTPUT_FPS, MAX_SLOT_BITRATE_KBPS, MAX_SUBTITLE_SLOTS,
    MIN_OUTPUT_FPS, SLOT_FORMAT_UNSUPPORTED, SLOT_MEDIUM_MISMATCH,
};
pub use placement::{
    DevicePin, GpuBudgetPolicy, MigrationPolicy, PinVendor, PlacementConfig, PlacementWeights,
};
pub use playback::{
    hls_mount_segment, host_header_hostname, is_ip_literal, resolve_hls_mounts,
    resolve_public_scheme, HlsMountRoute, PlaybackContext, PlaybackUrl,
};
pub use probe::{DetectionZone, Dwell, LoudnessTarget, Probe, ProbeKind};
pub use program::{ProgramId, ProgramKind, ProgramSpec};
pub use recording::{
    validate_iso, validate_program, DiskPolicy, IsoContainer, IsoRecording, ProgramFeed,
    ProgramRecording, RemuxFormat, RetentionPolicy, SegmentPolicy,
};
pub use rendition::{
    plan_from_config, AudioRenditionKey, AudioTrackId, EncodeCapabilities, MuxBinding,
    OutputTransport, RenditionAudioCodec, RenditionColorKey, RenditionPlan, RenditionPlanError,
    RenditionVideoCodec, VideoRenditionKey, MAX_AUDIO_RENDITIONS_PER_PROGRAM,
    MAX_VIDEO_RENDITIONS_PER_PROGRAM,
};
pub use routing::{
    AudioCrosspoint, AudioFeed, CellFeed, FollowAudio, OutputBus, OutputCrosspoint, OutputRef,
    RoutingRefs, RoutingTable, StreamRef, StreamSelector, SubtitleCrosspoint, VideoCrosspoint,
    VideoFeed, DEFAULT_MAX_OUTPUT_CLOCKS, MAIN_PROGRAM, MAX_OUTPUT_CLOCKS_LIMIT,
};
pub use salvo::{
    PatchCrosspoint, PatchDestinationSpec, PatchOnAir, PatchSourceSpec, Salvo, SourceRecall,
    TallyRecall, UmdRecall, MAX_PATCH_CROSSPOINTS,
};
pub use schema::{
    lower_rist_url, Border, Canvas, CanvasColor, Cell, CellQos, CellSource, ClockFaceConfig,
    ColorOverride, DeviceBackend, DisplayModeSpec, EpgMode, EpgSource, EventsConfig, Fps, Layout,
    MetadataCapability, MetadataField, OrientationMechanism, OrientationMode,
    OrientationTagCapability, OriginFollow, Output, OutputFlip, OutputMetadata, OutputMetadataPlan,
    OutputOrientation, OutputTimedMetadata, Overlay, PlaylistMetadata, Rect, RistAesBits,
    RistEncryption, RistOptions, RistPeer, RistProfile, RistUrlError, Source, SourceActivation,
    SourceAuth, SourceKind, SourceOrigin, SrtBackend, SrtEncryption, SrtKeyLength, SrtMode,
    SrtOptions,
};
pub use switcher::{
    keyer_cost, DownstreamKeyerConfig, KeyerLossPolicy, KeyerLossTrigger, KeyerRect, KeyerSize,
    KeyerType, MixEffectsConfig, MixerInput, MixerInputVideo, SwitcherConfig, UpstreamKeyerConfig,
    DEFAULT_KEYER_BUDGET, DEFAULT_KEYER_RATE, DSK_FOLD, INPUT_REF_PREFIX, KEYER_UPLOAD_WEIGHT,
    MAX_DOWNSTREAM_KEYERS, MAX_KEYER_RATE, MAX_MIXER_INPUTS, MAX_UPSTREAM_KEYERS, MIN_KEYER_FLY,
    USK_FOLD,
};
pub use sync_group::{SyncGroup, SyncGroupMode, SyncMember};
pub use tally::{BitColor, IndexCell, TallyProfile};
pub use timer::{
    compute as compute_timer, decompose as decompose_duration, frame_index, overrun_badge_word,
    TimerDirection, TimerError, TimerFormat, TimerOnTarget, TimerReadout, TimerState, TimerTarget,
};
pub use timing::{TimingConfig, MAX_LINK_OFFSET_MS, MAX_PTP_UTC_OFFSET_S};
pub use tls::TlsConfig;
pub use wall::{HeadConfig, WallBezel, WallConfig};
pub use weather::{WeatherBackground, WeatherConfig, WeatherLocation, WeatherTemplate};
pub use webrtc::{DurationString, IceServerConfig, IceServerKindConfig, WebrtcConfig};

/// The cold-start policy (ADR-W024): where `multiview run` takes its starting
/// **Running** state from.
///
/// The token is serde-typed, so an unknown value fails parse (validated by
/// construction) and the absent default is [`StartMode::Boot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StartMode {
    /// Start from the boot config file itself (the deliberate cold-start
    /// baseline). Any persisted `active.toml` from a previous run is ignored.
    #[default]
    Boot,
    /// Resume from `<config-dir>/.multiview/active.toml` (the last persisted
    /// Running state) when it exists, parses, AND validates; otherwise fall
    /// back to the boot document with a warning. The boot file stays the
    /// Loaded snapshot and the watch target in both modes.
    Resume,
}

/// A Cast receiver app id in its canonical form (8 upper-case hexadecimal
/// characters), or `None` when `raw` (surrounding whitespace trimmed) is not
/// one (ADR-0111).
#[must_use]
pub fn normalize_cast_app_id(raw: &str) -> Option<String> {
    let raw = raw.trim();
    (raw.len() == 8 && raw.bytes().all(|b| b.is_ascii_hexdigit())).then(|| raw.to_ascii_uppercase())
}

/// The management control-plane listener.
///
/// When present, `multiview run` serves the REST + WebSocket + SSE API, the
/// OpenAPI/Scalar docs (`/docs`), and — when the control plane is built with its
/// `embed-web` feature — the web UI, all on [`listen`](ControlConfig::listen)
/// alongside the engine. Absent ⇒ today's headless behaviour (the daemon binds
/// no listener). The control plane is isolation-safe (invariant #10): it reads
/// the engine's wait-free state slot and drop-oldest event broadcast and submits
/// to the non-blocking command bus, so it can never back-pressure the engine.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct ControlConfig {
    /// The socket address to bind, e.g. `"[::]:8080"` (all interfaces, IPv6
    /// dual-stack — accepts IPv4-mapped clients too) or `"[::1]:8080"`
    /// (loopback). IPv6-first: prefer the `[::]`/`[::1]` forms; a user-supplied
    /// IPv4 address (`"127.0.0.1:8080"`) still parses and binds, but is not the
    /// default. Validated as a parseable [`std::net::SocketAddr`] by
    /// [`MultiviewConfig::validate`].
    pub listen: String,
    /// The cold-start policy (ADR-W024): `"boot"` (default) starts from this
    /// config file; `"resume"` starts from the persisted Running state
    /// (`<config-dir>/.multiview/active.toml`) when it is valid, falling back
    /// to boot with a warning otherwise.
    #[serde(default)]
    pub start: StartMode,
    /// The externally-reachable base URL Cast media URLs are derived from
    /// (DEV-D2, ADR-M011), e.g. `"http://[2001:db8::7]:8080"` or — Cast
    /// devices being effectively IPv4-legacy in practice (conventions §10
    /// carve-out) — `"http://192.0.2.7:8080"`. Cast devices ignore
    /// DHCP-provided DNS and resolve via hardcoded public resolvers, so this
    /// must be an **IP literal** the device can reach (never a loopback,
    /// never `.local`, never a bare LAN name) or a **publicly resolvable**
    /// name. Scheme + non-emptiness are validated here; the full host rules
    /// are enforced by the cast driver's base parser at startup. Absent ⇒ no
    /// Cast delivery (cast sessions cannot derive a device-reachable URL and
    /// are refused).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cast_media_base: Option<String>,
    /// The registered custom Cast receiver app id (ADR-0111): exactly 8
    /// hexadecimal characters, as the Google Cast SDK Developer Console
    /// issued it (case-insensitive; used upper-case). Absent = no custom
    /// receiver: the browser sender uses Google's Default Media Receiver.
    /// The environment variable `MULTIVIEW_CAST_APP_ID` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cast_app_id: Option<String>,
    /// The externally-reachable **hostname** (no scheme, no port) viewer
    /// playback URLs are derived against (`GET
    /// /api/v1/outputs/{id}/playback`): substituted for a wildcard/loopback
    /// listener bind when building an `srt://`/`rist://` caller URL, and the
    /// host of an absolute `/hls/{mount}` playlist URL. Absent ⇒ the
    /// control plane falls back to the request's own `Host` header (an nginx
    /// reverse proxy passes `Host` through unchanged, so this is usually
    /// unnecessary); when neither is available the playback route returns an
    /// honest "no public host known" note instead of a guessed URL. Unlike
    /// [`cast_media_base`](Self::cast_media_base) this is a **bare
    /// hostname/IP literal**, no scheme and no port (every output's own port
    /// is substituted in per-URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_host: Option<String>,
    /// An explicit override for the scheme (`"http"` or `"https"`) used to
    /// build an absolute viewer URL (the HLS playlist, the WHEP play URL) —
    /// see [`multiview_config::resolve_public_scheme`] for the full
    /// priority order. Absent ⇒ the per-request `X-Forwarded-Proto` header
    /// decides, falling back to `"https"` when
    /// [`public_host`](Self::public_host) is configured, else `"http"`. Set
    /// this only when the front end does NOT set `X-Forwarded-Proto` (the
    /// production nginx config does, so this override is normally
    /// unnecessary). Validated as exactly `"http"` or `"https"` by
    /// [`MultiviewConfig::validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_scheme: Option<String>,
    /// The outbound-dial SSRF allowlist (SEC-02/SEC-04, CWE-918, ADR-M013): the
    /// operator CIDRs the managed-device poller and Cast session actor lock their
    /// outbound dial to. IPv6-first (e.g. `["fd00:db8::/32", "192.168.0.0/16"]`);
    /// a bare IP is a `/32` (IPv4) or `/128` (IPv6) host route.
    ///
    /// **Absent** ⇒ the non-breaking default: LAN devices (private/ULA/carrier)
    /// stay dialable while the never-legitimate ranges (loopback, link-local incl.
    /// the cloud-metadata IP, unspecified, multicast/broadcast) stay blocked.
    /// **Set** ⇒ *tightens* the dial — an allowlistable target is reachable only
    /// inside one of these CIDRs (the recommended SEC-04 hardening); an empty list
    /// denies every allowlistable range (globally-routable hosts only). Each entry
    /// is validated as a CIDR by [`MultiviewConfig::validate`], so a typo fails at
    /// config load (fail-closed) rather than silently widening the screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_dial_allow: Option<Vec<String>>,
    /// The realtime `Origin` allow-list (SEC-13 / CSWSH, ADR-RT011): extra browser
    /// origins permitted to open the WebSocket (`/api/v1/ws`) and SSE
    /// (`/api/v1/events`) streams, **in addition to** the always-allowed same-origin
    /// case (an `Origin` whose authority equals the request `Host`). Each entry is a
    /// full origin — `scheme://host[:port]`, e.g. `"https://ops.example"` or
    /// `"http://[2001:db8::7]:8080"` — matched case-insensitively.
    ///
    /// **Absent/empty** ⇒ same-origin only: the embed-web SPA served from the
    /// appliance works with no config. **Set** ⇒ also permit these origins (a
    /// separate web origin, or a reverse proxy that rewrites `Host`). A cross-origin
    /// WS/SSE handshake bypasses SOP/CORS, so this list is the CSWSH defense and is
    /// enforced even when auth is disabled. Each entry is validated as a
    /// `scheme://host` origin by [`MultiviewConfig::validate`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_origins: Vec<String>,
    /// Management-plane request-concurrency + rate limits (SEC-14 control-plane `DoS`
    /// floor): the concurrent-request cap plus the per-IP (pre-auth) and
    /// per-API-key (post-auth) token-bucket rates the control plane enforces.
    /// Absent ⇒ the secure defaults (limits enabled); validated by
    /// [`MultiviewConfig::validate`].
    #[serde(default)]
    pub limits: crate::limits::ManagementLimits,
    /// Control-plane TLS termination (TLS-0, [ADR-W029](../../docs/decisions/ADR-W029.md)):
    /// when present, the served management plane terminates HTTPS (rustls) on
    /// [`listen`](ControlConfig::listen) instead of plain HTTP; absent ⇒ plain
    /// HTTP (the default build pulls no native TLS dependency). `mode = "static"`
    /// carries operator-managed cert/key PEM paths. Validated for shape by
    /// [`MultiviewConfig::validate`]; the file contents are loaded (and a build
    /// without the control plane's `tls` feature rejects a configured section) at
    /// serve time by `multiview-control`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<crate::tls::TlsConfig>,
    /// Serve the web UI from this directory (a built `web/dist`: `index.html`
    /// plus the content-hashed `assets/`) instead of the copy embedded in the
    /// binary (slice 6, issue #292). Lets an operator deploy a UI build
    /// without rebuilding the engine, as the nginx site on mda001 did from
    /// `/var/www/conspect-ui/<sha>/`. Absent = the embedded UI (the default).
    /// Must be an absolute path; read at startup (a restart switches it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_dir: Option<std::path::PathBuf>,
}

/// Process-wide system settings.
///
/// Currently the NDI® runtime license-acceptance gate (ADR-0008 §7.5); future
/// process-wide settings join here as additional sub-tables. Absent ⇒ no system
/// settings are configured (NDI I/O stays inert — unaccepted).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemConfig {
    /// Source demand lifecycle tuning. Absent means the defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub demand: Option<DemandSettings>,
    /// The NDI® SDK runtime license-acceptance gate. Absent ⇒ NDI I/O is refused
    /// (`ndi_unlicensed`) and never started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ndi: Option<NdiSystemConfig>,
    /// `YouTube` live-ingest resolver settings (ADR-0015). Absent ⇒ `yt-dlp` is
    /// discovered on `PATH` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub youtube: Option<YoutubeSystemConfig>,
}

/// Process-wide `YouTube` resolver settings (ADR-0015 §6).
///
/// `yt-dlp` is discovered at runtime, never vendored. The service user's `PATH`
/// may not include where an operator installed it (e.g. `~/.local/bin`), so this
/// lets an operator pin an explicit path. The `MULTIVIEW_YOUTUBE_YT_DLP_PATH`
/// environment variable (12-factor; matches the existing `MULTIVIEW_*` env
/// pattern) takes precedence over this config field when both are set, mirroring
/// how other `MULTIVIEW_*` overrides are read directly from the process
/// environment rather than only from config.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YoutubeSystemConfig {
    /// An explicit path to the `yt-dlp` binary. Absent ⇒ resolved on `PATH` as
    /// `"yt-dlp"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yt_dlp_path: Option<String>,
    /// The address family `yt-dlp` resolves over (issue #498), for every
    /// `youtube` source without its own `address_family`. Absent ⇒ `auto`.
    /// The media fetch always follows the family the resolved URL is signed
    /// for, whatever this says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address_family: Option<YoutubeAddressFamily>,
}

/// The address family a `youtube` source's `yt-dlp` resolve runs over (issue
/// #498). `YouTube` can bot-check one family of a host and not the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum YoutubeAddressFamily {
    /// The system default first; a run `YouTube` bot-checks is repeated once
    /// over IPv4.
    #[default]
    Auto,
    /// Always IPv4 (`yt-dlp -4`).
    V4,
    /// Always IPv6 (`yt-dlp -6`).
    V6,
}

/// `[system.demand]`: how `on_demand` sources start and stop around their
/// consumers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DemandSettings {
    /// Process-wide default for automatic source lifecycle. When true,
    /// unconfigured sources are idle until demanded; false preserves the
    /// historical always-active default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic: Option<bool>,
    /// Default source `start_priority` within equal consumer ranks, higher first.
    /// This does not guarantee running resources or change class reservations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    /// Maximum number of source-start slots reserved from lower priority classes.
    /// This does not reserve CPU, memory, bandwidth, or running resources.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guaranteed_starts: Option<u32>,
    /// "Close after": seconds an `on_demand` source keeps running after its
    /// last consumer leaves. Default 30. (`linger_secs` is read as an alias.)
    #[serde(
        default,
        alias = "linger_secs",
        skip_serializing_if = "Option::is_none"
    )]
    pub close_after_secs: Option<u32>,
    /// "Start timeout": seconds a start may take to its first media before the
    /// source reads `failed`. Default 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_timeout_secs: Option<u32>,
    /// How many sources may start at once. Default 8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_starts: Option<u32>,
    /// Refuse a new preview-only source once this many demand-managed sources
    /// are resident or transitioning. Zero allows shared previews only.
    /// Not a limit on protected demand or on adding rails to an open source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_source_ceiling: Option<u32>,
    /// Refuse optional new preview video rails once this many video rails are
    /// resident or opening. Includes audio-only sources gaining video. Zero
    /// permits sharing existing pictures but not adding optional video decodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_video_ceiling: Option<u32>,
    /// How many timed-out source opens may still hold a thread before new
    /// starts are refused. Default 8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_stuck_opens: Option<u32>,
}

/// The operator's NDI® SDK runtime license acceptance (ADR-0008 §7.5).
///
/// NDI I/O (source **and** output) is gated twice: the off-by-default `ndi` build
/// feature, and this explicit, audited runtime acceptance. Until
/// `accept_license = true` — with the audit fields [`accepted_by`](Self::accepted_by)
/// and [`accepted_at`](Self::accepted_at) (who/when) — every configured NDI
/// source/output is refused with the `ndi_unlicensed` status and never started
/// (the output-clock invariant is untouched; the tile degrades).
///
/// The acceptance is **exported with config as a flag, never a secret**: it is
/// ordinary, version-controllable config (no `secret_ref`, nothing redacted) so
/// the legal acceptance travels with the configuration. It is a plain
/// constructable data struct (mirroring the runtime `LicenseAcceptance` the gate
/// consumes) so the control-plane settings handler and tests build it directly.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NdiSystemConfig {
    /// Operator confirmation that the NDI SDK license has been read and accepted.
    /// `false`/absent ⇒ all NDI I/O is refused (`ndi_unlicensed`).
    #[serde(default)]
    pub accept_license: bool,
    /// Audit — **who** accepted (operator id/principal). Required (non-empty) when
    /// `accept_license = true`; enforced at config load by
    /// [`MultiviewConfig::validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_by: Option<String>,
    /// Audit — **when** acceptance was recorded (free-form, e.g. RFC 3339).
    /// Required (non-empty) when `accept_license = true`; enforced at config load
    /// by [`MultiviewConfig::validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_at: Option<String>,
}

/// Maximum source registry cardinality (including runtime live admissions).
/// Membership intent holds at most one entry per source and never sheds an edit
/// or removal; source validation and API admission both enforce this bound.
pub const MAX_ADMITTED_SOURCES: usize = 1024;

/// A complete Multiview configuration document (config-as-code).
///
/// This is the whole-engine declarative state: canvas, layout strategy,
/// managed sources, cells, overlays, and outputs, plus a `schema_version` that
/// drives migration. It deserializes from TOML (human authoring) and JSON (the
/// canonical wire form) and round-trips losslessly between them.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct MultiviewConfig {
    /// Document schema version (drives migration).
    pub schema_version: u32,
    /// The output canvas.
    pub canvas: Canvas,
    /// The layout placement strategy.
    pub layout: Layout,
    /// Managed inputs (owners of ingest/decode/color/resilience).
    #[serde(default)]
    pub sources: Vec<Source>,
    /// Cells (tiles) and their source bindings.
    #[serde(default)]
    pub cells: Vec<Cell>,
    /// Overlay layers.
    #[serde(default)]
    pub overlays: Vec<Overlay>,
    /// Output sinks/servers.
    #[serde(default)]
    pub outputs: Vec<Output>,
    /// Program declarations; absent desugars to the legacy `main` program.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub programs: Vec<ProgramSpec>,
    /// Content-aware fault probes (black/freeze/silence/loudness), per cell.
    #[serde(default)]
    pub probes: Vec<Probe>,
    /// Tally profiles (bit↔colour palette, index↔cell address map).
    #[serde(default)]
    pub tally_profiles: Vec<TallyProfile>,
    /// Named atomic recalls (layout + source + tally + UMD).
    #[serde(default)]
    pub salvos: Vec<Salvo>,
    /// Multi-head video walls.
    #[serde(default)]
    pub walls: Vec<WallConfig>,
    /// Managed devices (ADR-M008): operator-adopted hardware — encoder/decoder
    /// appliances, display nodes, cast targets — as declarative **desired
    /// state**. Runtime status (online state, firmware, temperature, achieved
    /// skew) has no representation here and is never exported.
    #[serde(default)]
    pub devices: Vec<Device>,
    /// Presentation-sync groups over managed devices (ADR-M008 / ADR-M010):
    /// achieved tier = weakest member, per-member `offset_ms` trim, drift
    /// alarm beyond `target_skew_ms`.
    #[serde(default)]
    pub sync_groups: Vec<SyncGroup>,
    /// mDNS/DNS-SD discovery browse configuration (ADR-M008 §6): the
    /// operator-configured zowietek-control service type (the vendor's type is
    /// unverified — never fabricated) and any extra DNS-SD types to browse.
    /// Absent ⇒ only the built-in Cast + NDI types are browsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery: Option<DiscoveryConfig>,
    /// External source catalogues (`[catalogues.iptv_org]`, ADR-M015).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalogues: Option<CataloguesConfig>,
    /// Network-path diagnostics (`[network_diagnostics]`, docs/io/iptv-org.md §3a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_diagnostics: Option<NetworkDiagnosticsConfig>,
    /// `[network]`: the single network front door (ADR-0107). Slice 1: absent
    /// keeps the legacy listeners (WebRTC on `webrtc.udp_port`, `MoQ` on
    /// `MULTIVIEW_MOQ_BIND`); present, one dual-stack UDP socket on
    /// `network.https_port` carries both. Slice 5: the ACME settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkConfig>,
    /// The management control-plane listener. When present, `multiview run`
    /// serves the API + docs (+ web UI) alongside the engine; absent ⇒ headless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ControlConfig>,
    /// Config-declared API keys (ADR-W026): scoped, non-admin principals minted
    /// declaratively (secrets via `secret_env`, never inlined). Absent ⇒ only the
    /// bootstrap admin (env token) exists. Registered at startup by
    /// `multiview-cli`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<ApiConfig>,
    /// The shared WebRTC transport endpoint section (ADR-0048 §9): the single
    /// dual-stack UDP media socket every WebRTC role multiplexes onto — WHIP
    /// ingest (ADR-T014), WHEP preview, WHEP output viewers and the
    /// `whip_push` client (ADR-0049). An absent `[webrtc]` table yields the
    /// fully-defaulted [`WebrtcConfig`], and a default-valued section does not
    /// serialize.
    #[serde(default, skip_serializing_if = "WebrtcConfig::is_default")]
    pub webrtc: WebrtcConfig,
    /// The GPU work-placement policy (ADR-0018). Absent ⇒ the engine uses its
    /// conservative built-in defaults (single-GPU hosts add zero behaviour).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<PlacementConfig>,
    /// The audio routing block (ADR-R005): program-bus mix membership/gains and
    /// discrete per-input track wiring. Absent ⇒ no managed audio routing (the
    /// engine carries no audio for this document). The mix/encode/mux runtime
    /// that consumes these routes is `multiview-audio` + the engine (AUD-3/AUD-4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioRouting>,
    /// Typed Program/Preview M/E configuration; absent preserves legacy output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switcher: Option<SwitcherConfig>,
    /// The per-stream decoupled-routing crosspoint table (ADR-0034 / RT-4): the
    /// broadcast router/multiviewer model where inputs, layouts and outputs are
    /// independent resources wired by per-stream crosspoints. **Absent ⇒ the
    /// legacy single-program path** — the equivalent crosspoints are derived
    /// from the existing `cells`/`audio`/`outputs` fields by
    /// [`MultiviewConfig::routing_table`] (the desugar), so a v1/v2 document and
    /// its desugared v3 form route identically. Schema v3 introduces this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingTable>,
    /// Outbound presentation-timing knobs (ADR-M010 / DEV-C1): the per-
    /// deployment link offset every epoch consumer adds before presenting, and
    /// the optional PHC device the `ptp` build disciplines the epoch from.
    /// Absent ⇒ [`TimingConfig::default`] (a uniform 150 ms link offset,
    /// system-clock wall source).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<TimingConfig>,
    /// Process-wide system settings (ADR-0008 §7.5): currently the NDI® runtime
    /// license-acceptance gate (`[system.ndi] accept_license`). Absent ⇒ no
    /// system settings (NDI I/O stays inert — unaccepted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemConfig>,
    /// The media library (ADR-0057 Decision 1): a root directory plus declared
    /// [`MediaAsset`]s (stills, clips, audio). Absent ⇒ no media library is
    /// configured. Asset ids are referenced by media players' `default` and by
    /// [`SourceKind::Still`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_library: Option<MediaLibrary>,
    /// Media-player channels (ADR-0057 Decision 2): pre-declared, bus-selectable
    /// source channels, each owning one supervised ingest from boot. The MVP
    /// allows at most two ([`MultiviewConfig::validate`] enforces the bound).
    /// Bound onto the canvas by [`SourceKind::MediaPlayer`].
    #[serde(default)]
    pub media_players: Vec<MediaPlayer>,
    /// Declarative VT clip fills (ADR-0100 Decision 1, authored as
    /// `[[media_fill]]`): the desired state for how a media player's clip is
    /// produced — a `web_capture` of a site template or a `url_fetch`. Each fill
    /// binds exactly one declared [`MediaPlayer`]. A fill edit is **job intent**,
    /// not an engine-topology change: [`ConfigDiff`] reports it as the separate
    /// live-applicable `media_fills` section, never as restart-class `media`.
    /// Absent ⇒ no fills (the key is not emitted). The job runner, clip manifest
    /// and API surface live outside this crate.
    #[serde(default, rename = "media_fill", skip_serializing_if = "Vec::is_empty")]
    pub media_fills: Vec<MediaFill>,
    /// BOM weather locations (`[weather]`): the forecast/observation products
    /// the management-plane poller fetches and `weather` sources render.
    /// Absent ⇒ no locations (nothing is fetched).
    #[serde(default, skip_serializing_if = "WeatherConfig::is_empty")]
    pub weather: WeatherConfig,
    /// Managed IPTV playlist + XMLTV guide publication (epg-playlist). Absent ⇒
    /// nothing is published (`/iptv/*` answers 404). Presentation only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iptv: Option<IptvConfig>,
    /// The Graphics (CG) module (`[graphics]`): typed data sources, prepared
    /// items and playout channels. Absent ⇒ empty. Legacy `[weather]`
    /// locations remain effective `bom_weather` data sources.
    ///
    /// Boxed: one pointer in the (often moved/cloned) config document.
    #[serde(default, skip_serializing_if = "graphics::is_empty_boxed")]
    pub graphics: Box<GraphicsConfig>,
    /// `[events]`: retention bounds of the raw marker journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<EventsConfig>,
    /// `[cast]`: the cast transport ladder (ADR-0114): which rungs
    /// `POST /cast/<token>/ladder` may offer. Absent ⇒ `["hls"]`; a default
    /// section does not serialize.
    #[serde(default, skip_serializing_if = "cast::CastConfig::is_default")]
    pub cast: cast::CastConfig,
}

/// Shape-check the id a weather / graphics source references.
fn graphics_kind_refs(source_id: &str, kind: &SourceKind) -> Result<(), ConfigError> {
    match kind {
        SourceKind::Weather { location, .. } => weather::validate_source_ref(source_id, location),
        SourceKind::Graphic { item: target }
        | SourceKind::GraphicsChannel {
            channel: target, ..
        } => graphics::validate_source_ref(source_id, "target", target),
        _ => Ok(()),
    }
}

/// Parse a `#RGB` / `#RRGGBB` hex color into its `(r, g, b)` bytes.
///
/// Returns `None` for anything that is not a `#`-prefixed 3- or 6-digit ASCII
/// hex triplet. Shared by config validation and the synthetic `solid` source
/// generator so that a config which validates renders the exact colour asked
/// for. Allocation-free and slicing-free (guardrail-clean for the data plane).
#[must_use]
pub fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // Decode two ASCII hex digits into one byte without slicing.
    let byte = |hi: u8, lo: u8| -> Option<u8> {
        let buf = [hi, lo];
        let text = core::str::from_utf8(&buf).ok()?;
        u8::from_str_radix(text, 16).ok()
    };
    let b = hex.as_bytes();
    match b.len() {
        3 => {
            let r = *b.first()?;
            let g = *b.get(1)?;
            let bl = *b.get(2)?;
            Some((byte(r, r)?, byte(g, g)?, byte(bl, bl)?))
        }
        6 => Some((
            byte(*b.first()?, *b.get(1)?)?,
            byte(*b.get(2)?, *b.get(3)?)?,
            byte(*b.get(4)?, *b.get(5)?)?,
        )),
        _ => None,
    }
}

impl MultiviewConfig {
    /// Parse a configuration document from TOML text.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::TomlParse`] if the text is not valid TOML matching
    /// the schema (including a float `fps`, an unknown enum `kind`, or a
    /// malformed `fps` string).
    pub fn load_from_toml(text: &str) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(|e| ConfigError::TomlParse(e.to_string()))
    }

    /// Parse a configuration document from JSON text.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::JsonParse`] if the text is not valid JSON matching
    /// the schema.
    pub fn load_from_json(text: &str) -> Result<Self, ConfigError> {
        serde_json::from_str(text).map_err(|e| ConfigError::JsonParse(e.to_string()))
    }

    /// Serialize this document to TOML text.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::TomlSerialize`] if serialization fails.
    pub fn to_toml(&self) -> Result<String, ConfigError> {
        toml::to_string(self).map_err(|e| ConfigError::TomlSerialize(e.to_string()))
    }

    /// Serialize this document to JSON text (the canonical wire form).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::JsonSerialize`] if serialization fails.
    pub fn to_json(&self) -> Result<String, ConfigError> {
        serde_json::to_string_pretty(self).map_err(|e| ConfigError::JsonSerialize(e.to_string()))
    }

    /// Return declared programs, or the implicit legacy main program.
    #[must_use]
    pub fn effective_programs(&self) -> Vec<ProgramSpec> {
        if self.programs.is_empty() {
            vec![ProgramSpec::main_multiview(
                self.canvas.clone(),
                self.layout.clone(),
                self.cells.clone(),
                self.overlays.clone(),
                self.outputs.clone(),
            )]
        } else {
            self.programs.clone()
        }
    }

    /// Keep the sole declared program consistent with live top-level edits.
    pub fn refresh_single_program(&mut self) {
        if let [program] = self.programs.as_mut_slice() {
            let ProgramKind::Multiview {
                canvas,
                layout,
                cells,
                overlays,
            } = &mut program.kind;
            canvas.clone_from(&self.canvas);
            layout.clone_from(&self.layout);
            cells.clone_from(&self.cells);
            overlays.clone_from(&self.overlays);
            program.outputs.clone_from(&self.outputs);
        }
    }

    /// Program audio is declared, never silently enabled for legacy configs.
    #[must_use]
    pub fn declares_program_audio(&self) -> bool {
        self.audio.is_some() || self.switcher.is_some()
    }

    /// Validate every semantic invariant this crate owns.
    ///
    /// Enforces, in addition to [`multiview_core::layout::Layout::validate`] on the
    /// **solved** geometry:
    /// - `schema_version` is supported;
    /// - source ids are unique and non-empty;
    /// - cell ids are unique and non-empty;
    /// - every grid cell's `area` exists in the grid's area map, and every cell
    ///   is placed by exactly one of `area`/`rect`;
    /// - every `cells.source.input_id` resolves to a declared source id;
    /// - at least one output is declared, each with a non-empty codec;
    /// - the canvas cadence is a usable rational (invariant #3);
    /// - every probe/tally-profile/salvo references a declared cell (and every
    ///   salvo source-recall references a declared source), and each is
    ///   internally consistent;
    /// - every declared video wall passes the core wall invariants;
    /// - device ids are unique, each device satisfies its driver's
    ///   requirements (ADR-M008), and every display assignment resolves to a
    ///   declared output / wall head;
    /// - sync-group ids are unique, every member references a declared
    ///   device, no device belongs to two groups, and skew/offset bounds are
    ///   sane;
    /// - every `[discovery]` service type is a well-formed DNS-SD type
    ///   (`_name._tcp` / `_name._udp`, optionally `.local.`-suffixed);
    /// - the `[webrtc]` section (ADR-0048 §9) carries a usable non-zero media
    ///   port, session pool, idle-GC horizon, advertised addresses and CORS
    ///   origins;
    /// - every `[[media_fill]]` id/template id is well-shaped, its kind payload
    ///   is consistent, and its view, parameters, URL and terms block pass
    ///   [`MediaFill::validate_with`] — including any template capture
    ///   constraint supplied through [`TemplateConstraints`], and (under an
    ///   injected clock) a `terms.accepted_at` that is not in the future.
    ///
    /// This is the clock-free, constraint-free form: see
    /// [`validate_with`](Self::validate_with) for the deterministic form used by
    /// callers that own a clock or the template registry.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] (or a more specific variant from the
    /// grid solver / cadence parse) naming the first violated invariant.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_with(None, None)
    }

    /// [`validate`](Self::validate) with an optional [`TemplateConstraints`]
    /// hook and an optional injected `now` (ADR-0101 Decisions 1/7).
    ///
    /// `constraints` supplies the per-template capture rules the generic config
    /// schema deliberately does not know — `multiview-webengine` provides the
    /// concrete implementation once templates land (ADR-0101 Decision 1);
    /// `None` applies none. `now` is the clock a media fill's
    /// `terms.accepted_at` is checked against; `None` skips that check because
    /// the default build carries no clock (the API stamps the timestamp and the
    /// runner enforces the terms-version match — see [`TermsAcceptance`]).
    ///
    /// Every other invariant is enforced identically in all three forms.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] (or a more specific variant from the
    /// grid solver / cadence parse) naming the first violated invariant.
    pub fn validate_with(
        &self,
        constraints: Option<&dyn TemplateConstraints>,
        now: Option<DateTime<Utc>>,
    ) -> Result<(), ConfigError> {
        if self.schema_version == 0 {
            return Err(ConfigError::Validation(
                "schema_version must be >= 1".to_owned(),
            ));
        }

        self.validate_unique_ids()?;
        if let Some(demand) = self.system.as_ref().and_then(|system| system.demand) {
            if let Some(guaranteed) = demand.guaranteed_starts {
                if guaranteed > demand.max_concurrent_starts.unwrap_or(8) {
                    return Err(ConfigError::Validation(format!(
                        "system.demand.guaranteed_starts ({guaranteed}) cannot exceed max_concurrent_starts ({})",
                        demand.max_concurrent_starts.unwrap_or(8)
                    )));
                }
            }
        }
        if let Some(iptv) = &self.iptv {
            // Structural only: references are resolved when the publication is
            // edited and again when it is served, so deleting a published
            // source/output is never blocked — it simply drops out.
            iptv.validate(None, None)?;
        }
        if self.sources.len() > MAX_ADMITTED_SOURCES {
            return Err(ConfigError::Validation(format!(
                "sources exceeds the live source capacity of {MAX_ADMITTED_SOURCES}"
            )));
        }
        self.validate_sources()?;
        self.validate_cell_bindings()?;
        self.validate_outputs()?;
        self.validate_programs_and_switcher()?;
        self.validate_audio()?;
        self.validate_probes()?;
        self.validate_tally_profiles()?;
        self.validate_salvos()?;
        self.validate_walls()?;
        self.validate_devices()?;
        self.validate_sync_groups()?;
        self.validate_discovery()?;
        if let Some(iptv) = self.catalogues.as_ref().and_then(|c| c.iptv_org.as_ref()) {
            iptv.validate()?;
        }
        self.validate_api()?;
        self.validate_control()?;
        if let Some(network) = &self.network {
            network.validate()?;
        }
        self.validate_webrtc()?;
        self.validate_system()?;
        self.validate_placement()?;
        self.validate_routing()?;
        self.validate_media_with(constraints, now)?;
        self.weather.validate()?;
        self.graphics.validate(&self.weather)?;
        if let Some(timing) = &self.timing {
            timing.validate()?;
        }
        self.cast.validate()?;

        // Solving + the core structural check covers geometry (rects in 0..1,
        // positive extent, valid cadence) and grid wiring (areas resolve).
        let layout = self.solve_layout()?;
        layout.validate().map_err(|e| match e {
            multiview_core::Error::Config(msg) => ConfigError::Validation(msg),
            other => ConfigError::Validation(other.to_string()),
        })?;

        Ok(())
    }

    /// [`validate`](Self::validate) with a deterministic injected `now`
    /// (ADR-0101 Decision 7): a media fill's `terms.accepted_at` may not lead
    /// `now` by more than five minutes. No template constraints are applied.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] naming the first violated invariant.
    pub fn validate_with_now(&self, now: DateTime<Utc>) -> Result<(), ConfigError> {
        self.validate_with(None, Some(now))
    }

    /// Validate per-source kind-specific fields so a config that validates cannot
    /// fail at render time: a `solid` colour must be a parseable hex string, and a
    /// `clock` timezone offset must be a real UTC offset (`-720..=840` minutes).
    fn validate_sources(&self) -> Result<(), ConfigError> {
        for source in &self.sources {
            source.validate()?;
        }
        Ok(())
    }

    /// Validate the `[discovery]` browse configuration (ADR-M008 §6): every
    /// configured DNS-SD service type is well-formed
    /// ([`DiscoveryConfig::validate`]).
    fn validate_discovery(&self) -> Result<(), ConfigError> {
        match &self.discovery {
            Some(discovery) => discovery.validate(),
            None => Ok(()),
        }
    }

    /// Validate the `[api]` config-declared API keys (ADR-W026): unique key ids,
    /// a `secret_env` per key, well-formed `program:` output grants, and
    /// DNS-label discovery domains ([`ApiConfig::validate`]).
    fn validate_api(&self) -> Result<(), ConfigError> {
        match &self.api {
            Some(api) => api.validate(),
            None => Ok(()),
        }
    }

    /// Validate managed devices (ADR-M008): each is internally consistent
    /// ([`Device::validate`]), ids are unique, and every display assignment
    /// resolves — an `{ output = … }` ref to a declared output's stable id,
    /// a `{ wall_head = … }` ref to a head of a declared video wall.
    fn validate_devices(&self) -> Result<(), ConfigError> {
        let output_ids = self.output_ids();
        let outputs: HashSet<&str> = output_ids.iter().map(String::as_str).collect();
        let wall_heads: HashSet<&str> = self
            .walls
            .iter()
            .flat_map(|wall| wall.heads.iter().map(|head| head.id.as_str()))
            .collect();

        let mut seen: HashSet<&str> = HashSet::with_capacity(self.devices.len());
        for device in &self.devices {
            device.validate()?;
            if !seen.insert(device.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate device id {:?}",
                    device.id
                )));
            }
            if let Some(display) = &device.display {
                match &display.assign {
                    // The payload (must be `true`) is checked by `Device::validate`.
                    DisplayAssign::Program(_) => {}
                    DisplayAssign::Output(output) => {
                        if !outputs.contains(output.as_str()) {
                            return Err(ConfigError::Validation(format!(
                                "device {:?} display assignment references unknown output \
                                 {output:?}",
                                device.id
                            )));
                        }
                    }
                    DisplayAssign::WallHead(head) => {
                        if !wall_heads.contains(head.as_str()) {
                            return Err(ConfigError::Validation(format!(
                                "device {:?} display assignment references unknown wall head \
                                 {head:?}",
                                device.id
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Validate sync groups (ADR-M008 / ADR-M010): each is internally
    /// consistent ([`SyncGroup::validate`]), ids are unique, every member
    /// references a declared device, and a device belongs to **at most one**
    /// group (two groups disagreeing about one device's presentation trim is
    /// unsatisfiable).
    fn validate_sync_groups(&self) -> Result<(), ConfigError> {
        let devices: HashMap<&str, &DeviceDriver> = self
            .devices
            .iter()
            .map(|d| (d.id.as_str(), &d.driver))
            .collect();
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.sync_groups.len());
        // Which group already claimed each member device.
        let mut membership: HashMap<&str, &str> = HashMap::new();
        for group in &self.sync_groups {
            group.validate()?;
            if !seen.insert(group.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate sync group id {:?}",
                    group.id
                )));
            }
            for member in &group.members {
                match devices.get(member.device.as_str()) {
                    None => {
                        return Err(ConfigError::Validation(format!(
                            "sync group {:?} references unknown device {:?}",
                            group.id, member.device
                        )));
                    }
                    Some(DeviceDriver::Cast) => {
                        return Err(ConfigError::Validation(format!(
                            "sync group {:?} includes cast device {:?}: cast outputs are Tier D \
                             (seconds of receiver buffering, no sync surface) and are never sync \
                             participants (ADR-M011)",
                            group.id, member.device
                        )));
                    }
                    Some(_) => {}
                }
                if let Some(previous) = membership.insert(member.device.as_str(), &group.id) {
                    return Err(ConfigError::Validation(format!(
                        "device {:?} is a member of sync groups {previous:?} and {:?} (a \
                         device may belong to at most one sync group)",
                        member.device, group.id
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validate the media library and media players (ADR-0057 Decisions 1/2,
    /// ADR-0097 vamp window, [media-playout §3/§15](../docs/research/media-playout.md)):
    ///
    /// - each asset's playout window nests as `in_point ≤ vamp_in < vamp_out ≤
    ///   out_point` when the fields are present (a zero-length or half-specified
    ///   vamp window is rejected), and `in_point ≤ out_point` when only those are
    ///   present;
    /// - asset ids and player ids are each unique;
    /// - every player `default` resolves to a declared asset, and every
    ///   [`SourceKind::Still`] / [`SourceKind::MediaPlayer`] binding resolves to a
    ///   declared asset / player;
    /// - the MVP bound of **at most two** media players is respected;
    /// - every [`MediaFill`] id is unique, its `player` is a declared player,
    ///   at most one fill targets each player, and the fill itself passes
    ///   [`MediaFill::validate_with`] under the caller's optional template
    ///   constraints and injected clock (ADR-0100 Decision 1, ADR-0101
    ///   Decision 7).
    fn validate_media_with(
        &self,
        constraints: Option<&dyn TemplateConstraints>,
        now: Option<DateTime<Utc>>,
    ) -> Result<(), ConfigError> {
        // Asset ids (also the resolution set for `Still`/player `default` refs).
        let mut asset_ids: HashSet<&str> = HashSet::new();
        if let Some(library) = &self.media_library {
            asset_ids.reserve(library.assets.len());
            for asset in &library.assets {
                if !asset_ids.insert(asset.id.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "duplicate media asset id {:?}",
                        asset.id
                    )));
                }
                Self::validate_asset_window(asset)?;
            }
        }

        // MVP bound: at most two media-player channels.
        if self.media_players.len() > 2 {
            return Err(ConfigError::Validation(format!(
                "{} media players configured: the MVP allows at most 2 (ADR-0057)",
                self.media_players.len()
            )));
        }

        // Player ids unique + every `default` resolves to a declared asset.
        let mut player_ids: HashSet<&str> = HashSet::with_capacity(self.media_players.len());
        for player in &self.media_players {
            if !player_ids.insert(player.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate media player id {:?}",
                    player.id
                )));
            }
            if let Some(asset) = &player.default {
                if !asset_ids.contains(asset.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "media player {:?} default references unknown asset {asset:?}",
                        player.id
                    )));
                }
            }
        }

        // Declarative VT clip fills (ADR-0100 Decision 1): ids are unique, the
        // bound `player` is a declared player, and at most one fill targets each
        // player (two fills would fight over one slot). Per-fill rules (kind,
        // durations, URL, terms, alpha) live in `MediaFill::validate`.
        let mut fill_ids: HashSet<&str> = HashSet::with_capacity(self.media_fills.len());
        let mut filled_players: HashMap<&str, &str> =
            HashMap::with_capacity(self.media_fills.len());
        for fill in &self.media_fills {
            fill.validate_with(constraints, now)?;
            if !fill_ids.insert(fill.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate media fill id {:?}",
                    fill.id
                )));
            }
            if !player_ids.contains(fill.player.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "media fill {:?} references unknown media player {:?}",
                    fill.id, fill.player
                )));
            }
            if let Some(previous) = filled_players.insert(fill.player.as_str(), fill.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "media player {:?} is targeted by media fills {previous:?} and {:?}: at most \
                     one fill per player (ADR-0100 decision 1)",
                    fill.player, fill.id
                )));
            }
        }

        // Source bindings resolve: `Still { asset }` → an asset, `MediaPlayer {
        // player }` → a player.
        for source in &self.sources {
            match &source.kind {
                SourceKind::Still { asset } if !asset_ids.contains(asset.as_str()) => {
                    return Err(ConfigError::Validation(format!(
                        "source {:?} still binding references unknown asset {asset:?}",
                        source.id
                    )));
                }
                SourceKind::MediaPlayer { player } if !player_ids.contains(player.as_str()) => {
                    return Err(ConfigError::Validation(format!(
                        "source {:?} media_player binding references unknown player {player:?}",
                        source.id
                    )));
                }
                _ => {}
            }
            // Source and player ids share one frame-store namespace (ADR-M012):
            // a source may reuse a player's id only as that player's own binding.
            if player_ids.contains(source.id.as_str()) {
                let own_binding = matches!(
                    &source.kind,
                    SourceKind::MediaPlayer { player } if *player == source.id
                );
                if !own_binding {
                    return Err(ConfigError::Validation(format!(
                        "source {:?} reuses media player id {:?}: only a media_player source \
                         bound to that same player may share its id",
                        source.id, source.id
                    )));
                }
            }
        }

        Ok(())
    }

    /// Validate a single asset's integer-frame playout window (ADR-0097): the
    /// vamp pair must be both-present-or-both-absent, and the four points must
    /// nest as `in_point ≤ vamp_in < vamp_out ≤ out_point`. With only `in`/`out`
    /// present, `in_point ≤ out_point` is enforced. Absent endpoints default to
    /// the open bounds (`0` / `u64::MAX`) so the nesting checks compose.
    fn validate_asset_window(asset: &MediaAsset) -> Result<(), ConfigError> {
        let in_point = asset.in_point_frames.unwrap_or(0);
        let out_point = asset.out_point_frames.unwrap_or(u64::MAX);
        if in_point > out_point {
            return Err(ConfigError::Validation(format!(
                "media asset {:?}: in_point_frames {in_point} > out_point_frames {out_point}",
                asset.id
            )));
        }
        match (asset.vamp_in_frames, asset.vamp_out_frames) {
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => {
                return Err(ConfigError::Validation(format!(
                    "media asset {:?}: vamp_in_frames and vamp_out_frames must both be set or \
                     both omitted (a half-specified vamp window is ambiguous)",
                    asset.id
                )));
            }
            (Some(vamp_in), Some(vamp_out)) => {
                // Reject a degenerate (zero-length) vamp segment and any window
                // not nested as in ≤ vamp_in < vamp_out ≤ out.
                if !(in_point <= vamp_in && vamp_in < vamp_out && vamp_out <= out_point) {
                    return Err(ConfigError::Validation(format!(
                        "media asset {:?}: vamp window must satisfy in_point ≤ vamp_in < \
                         vamp_out ≤ out_point (got in={in_point} vamp_in={vamp_in} \
                         vamp_out={vamp_out} out={out_point})",
                        asset.id
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validate the optional control-plane listener: its `listen` must parse as a
    /// [`std::net::SocketAddr`], so a typo fails at config-validation time rather
    /// than when `multiview run` tries to bind the socket.
    fn validate_control(&self) -> Result<(), ConfigError> {
        if let Some(control) = &self.control {
            control
                .listen
                .parse::<std::net::SocketAddr>()
                .map_err(|e| {
                    ConfigError::Validation(format!(
                        "control.listen {:?} is not a valid socket address: {e}",
                        control.listen
                    ))
                })?;
            if let Some(base) = &control.cast_media_base {
                // Shape only: http/https + non-empty. The host rules (IP
                // literal / publicly resolvable, never loopback or `.local`)
                // are enforced by the cast driver's base parser at startup
                // (DEV-D2, ADR-M011) — this layer has no URL model.
                if base.is_empty() {
                    return Err(ConfigError::Validation(
                        "control.cast_media_base is empty (omit the field to disable Cast \
                         delivery)"
                            .to_owned(),
                    ));
                }
                if !(base.starts_with("http://") || base.starts_with("https://")) {
                    return Err(ConfigError::Validation(format!(
                        "control.cast_media_base {base:?} must be an http:// or https:// base \
                         URL (Cast receivers fetch HLS over HTTP)"
                    )));
                }
            }
            if let Some(app_id) = &control.cast_app_id {
                if normalize_cast_app_id(app_id).is_none() {
                    return Err(ConfigError::Validation(format!(
                        "control.cast_app_id {app_id:?} must be the 8 hexadecimal characters of \
                         a registered Cast receiver app id (omit it to use Google's Default \
                         Media Receiver)"
                    )));
                }
            }
            if let Some(host) = &control.public_host {
                // A bare hostname/IP literal: non-empty, no scheme, no path/query,
                // no port (every output's own port is substituted in per-URL). A
                // bracketed IPv6 literal is accepted and kept bracketed.
                if host.is_empty() {
                    return Err(ConfigError::Validation(
                        "control.public_host is empty (omit the field to fall back to the \
                         request Host header)"
                            .to_owned(),
                    ));
                }
                if host.contains("://") {
                    return Err(ConfigError::Validation(format!(
                        "control.public_host {host:?} must be a bare hostname/IP literal, not a \
                         URL (no scheme)"
                    )));
                }
                let unbracketed = host.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
                let is_valid_ipv6_literal =
                    unbracketed.is_some_and(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok());
                if host.contains(['/', '?', '#', ':']) && !is_valid_ipv6_literal {
                    return Err(ConfigError::Validation(format!(
                        "control.public_host {host:?} must be a bare hostname/IP literal (no \
                         path, query, or port) — bracket an IPv6 literal as [::1]"
                    )));
                }
            }
            if let Some(scheme) = &control.public_scheme {
                if scheme != "http" && scheme != "https" {
                    return Err(ConfigError::Validation(format!(
                        "control.public_scheme {scheme:?} must be exactly \"http\" or \"https\""
                    )));
                }
            }
            if let Some(cidrs) = &control.device_dial_allow {
                // Build the dial policy purely to validate every CIDR — a typo
                // must fail at config load (fail-closed), not be silently ignored
                // and leave the dial screen wider than the operator intended
                // (SEC-02/SEC-04, ADR-M013). This is the same parser the runtime
                // dial policy is built from.
                crate::device::net_guard::DialPolicy::from_cidrs(cidrs).map_err(|e| {
                    ConfigError::Validation(format!("control.device_dial_allow: {e}"))
                })?;
            }
            for origin in &control.allowed_origins {
                // Strictly parse each entry as a serialized origin (scheme://host
                // [:port], nothing else). A malformed entry must fail at config
                // load — a silently never-matching allow-list line is a fail-open
                // usability trap (SEC-13): the operator believes an origin is
                // permitted when it can never match. The same parser backs the
                // runtime `AllowedOrigins` construction + request-header check
                // (`crate::origin::Origin`), so config and runtime cannot diverge.
                crate::origin::Origin::parse(origin).map_err(|err| {
                    ConfigError::Validation(format!(
                        "control.allowed_origins entry {origin:?} is not a valid scheme://host \
                         origin: {err} (e.g. \"https://ops.example\" or \
                         \"http://[2001:db8::7]:8080\")"
                    ))
                })?;
            }
            // The management-plane request-concurrency + rate limits (SEC-14): a zero
            // concurrency cap or a zero token-bucket burst/refill would turn the
            // DoS floor into a self-inflicted outage, so reject it at config load.
            control.limits.validate()?;
            // Control-plane TLS termination (TLS-0, ADR-W029): reject an empty
            // cert/key path at config load rather than at first bind. File
            // existence/parse is checked at serve time (a config may be authored
            // off the deployment host).
            if let Some(tls) = &control.tls {
                tls.validate()?;
            }
            if let Some(dir) = &control.ui_dir {
                if !dir.is_absolute() {
                    return Err(ConfigError::Validation(format!(
                        "control.ui_dir must be an absolute path (got {})",
                        dir.display()
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validate the `[webrtc]` section (ADR-0048 §9): a non-zero media port, a
    /// non-empty session pool, a non-zero idle-GC horizon, and advertised
    /// addresses / CORS origins that are structurally usable. The defaulted
    /// (absent) section always validates.
    fn validate_webrtc(&self) -> Result<(), ConfigError> {
        self.webrtc.validate()
    }

    /// Validate the optional `[system.ndi]` license-acceptance gate (ADR-0008
    /// §7.5): when `accept_license = true`, the audit fields `accepted_by` +
    /// `accepted_at` (who/when) must be present and non-empty — the same who/when
    /// invariant the runtime `NdiLicense::accept` enforces, surfaced at
    /// config-load so a malformed acceptance fails fast rather than at first NDI
    /// start. Declining (`accept_license = false`) needs no audit.
    fn validate_system(&self) -> Result<(), ConfigError> {
        let Some(ndi) = self.system.as_ref().and_then(|s| s.ndi.as_ref()) else {
            return Ok(());
        };
        if !ndi.accept_license {
            return Ok(());
        }
        let nonblank = |f: &Option<String>| f.as_deref().is_some_and(|s| !s.trim().is_empty());
        if !nonblank(&ndi.accepted_by) || !nonblank(&ndi.accepted_at) {
            return Err(ConfigError::Validation(
                "system.ndi.accept_license = true requires the audit fields \
                 accepted_by and accepted_at (who/when); add them, or set \
                 accept_license = false to decline"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// Flatten this document into a validated-shape [`multiview_core::layout::Layout`].
    ///
    /// Grid cells are placed by solving the CSS grid; absolute cells use their
    /// declared `rect`. The returned layout is *structurally* assembled — call
    /// [`multiview_core::layout::Layout::validate`] (or [`MultiviewConfig::validate`])
    /// to enforce its invariants.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Grid`] for an unsolvable grid, or
    /// [`ConfigError::Validation`] when a cell lacks a placement, references an
    /// unknown grid area, or a grid cell appears under a non-grid layout.
    pub fn solve_layout(&self) -> Result<CoreLayout, ConfigError> {
        let canvas = self.core_canvas();

        let grid_rects = match self.layout.as_grid_layout()? {
            Some(grid) => Some(grid::solve(&grid, self.canvas.width, self.canvas.height)?),
            None => None,
        };

        let mut cells = Vec::with_capacity(self.cells.len());
        for cell in &self.cells {
            let core_cell = Self::solve_cell(cell, grid_rects.as_deref())?;
            cells.push(core_cell);
        }

        Ok(CoreLayout {
            name: format!("schema_v{}", self.schema_version),
            canvas,
            cells,
        })
    }

    /// Build the core canvas (geometry + exact cadence) from this document.
    fn core_canvas(&self) -> CoreCanvas {
        let cadence = self.canvas.fps.rational();
        CoreCanvas {
            width: self.canvas.width,
            height: self.canvas.height,
            fps_num: cadence.num,
            fps_den: cadence.den,
        }
    }

    /// Resolve one schema cell into a core cell, placing it by grid area or
    /// absolute rect. Shared with [`layout_doc::LayoutDocument::solve_named`]
    /// (the stored named-layout solve, ADR-W019) so a stored body and the
    /// working config solve cells identically.
    pub(crate) fn solve_cell(
        cell: &Cell,
        grid_rects: Option<&[grid::AreaRect]>,
    ) -> Result<CoreCell, ConfigError> {
        let (x, y, w, h) = match (&cell.area, &cell.rect) {
            (Some(_), Some(_)) => {
                return Err(ConfigError::Validation(format!(
                    "cell {:?} declares both `area` and `rect`; choose exactly one",
                    cell.id
                )));
            }
            (Some(area), None) => {
                let rects = grid_rects.ok_or_else(|| {
                    ConfigError::Validation(format!(
                        "cell {:?} uses grid `area` {area:?} but the layout is not a grid",
                        cell.id
                    ))
                })?;
                let found = rects.iter().find(|r| &r.name == area).ok_or_else(|| {
                    ConfigError::Validation(format!(
                        "cell {:?} references unknown grid area {area:?}",
                        cell.id
                    ))
                })?;
                (found.x, found.y, found.w, found.h)
            }
            (None, Some(rect)) => (rect.x, rect.y, rect.w, rect.h),
            (None, None) => {
                return Err(ConfigError::Validation(format!(
                    "cell {:?} has neither `area` nor `rect`",
                    cell.id
                )));
            }
        };

        // `CoreCell` carries only what the compositor drive renders today:
        // geometry (x/y/w/h), z-order, fit, the `source.input_id` binding, and
        // per-tile opacity. The remaining schema `Cell` fields — `align`,
        // `corner_radius`, `scaler`, `visible`, `static_friendly`, `border`, and
        // `qos` — are intentionally NOT mapped here: ADR-W019 carries them in the
        // stored/working config document (persisted, exported, round-tripped) and
        // the `apply-layout` API reports them as `carried_only`, but compositing
        // them is drive work not yet built. They are BLOCKED-not-dead
        // (planned-but-unwired), not rule-6 dead fields — do not delete them to
        // "tidy" this mapper; wire the compositor instead.
        Ok(CoreCell {
            x,
            y,
            w,
            h,
            z: cell.z,
            fit: parse_fit(cell.fit.as_deref()),
            source: cell.source.input_id.clone(),
            // Per-tile opacity: a fully-opaque hard-cover (1.0) when the document
            // omits it, matching the core `Cell` default. The compositor honours
            // it in the premultiplied linear-light `over` blend; out-of-range
            // values are rejected by `Layout::validate` downstream.
            opacity: cell.opacity.unwrap_or(1.0),
        })
    }

    /// Reject empty/duplicate source and cell ids.
    fn validate_unique_ids(&self) -> Result<(), ConfigError> {
        let mut seen_sources: HashSet<&str> = HashSet::with_capacity(self.sources.len());
        for source in &self.sources {
            if source.id.is_empty() {
                return Err(ConfigError::Validation(
                    "a source has an empty id".to_owned(),
                ));
            }
            if !seen_sources.insert(source.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate source id {:?}",
                    source.id
                )));
            }
        }
        let mut seen_cells: HashSet<&str> = HashSet::with_capacity(self.cells.len());
        for cell in &self.cells {
            if cell.id.is_empty() {
                return Err(ConfigError::Validation("a cell has an empty id".to_owned()));
            }
            if !seen_cells.insert(cell.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate cell id {:?}",
                    cell.id
                )));
            }
        }
        Ok(())
    }

    /// Ensure every `cells.source.input_id` resolves to a declared source.
    fn validate_cell_bindings(&self) -> Result<(), ConfigError> {
        let source_ids: HashSet<&str> = self.sources.iter().map(|s| s.id.as_str()).collect();
        for cell in &self.cells {
            if let Some(input_id) = &cell.source.input_id {
                if !source_ids.contains(input_id.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "cell {:?} binds unknown source input_id {input_id:?}",
                        cell.id
                    )));
                }
            } else if cell.source.kind.is_none() {
                // Neither a managed reference nor an inline spec: nothing to render.
                return Err(ConfigError::Validation(format!(
                    "cell {:?} has no source binding (neither input_id nor inline kind)",
                    cell.id
                )));
            }
        }
        Ok(())
    }

    fn validate_programs_and_switcher(&self) -> Result<(), ConfigError> {
        if self.programs.len() > 1 {
            return Err(ConfigError::Validation(
                "multiple programs require the MP-7 runtime; exactly one is supported".into(),
            ));
        }
        if let [program] = self.programs.as_slice() {
            let ProgramKind::Multiview {
                canvas,
                layout,
                cells,
                overlays,
            } = &program.kind;
            if canvas != &self.canvas
                || layout != &self.layout
                || cells != &self.cells
                || overlays != &self.overlays
                || program.outputs != self.outputs
            {
                return Err(ConfigError::Validation(format!(
                    "declared program {:?} disagrees with the active legacy canvas/layout/cells/overlays/outputs",
                    program.id
                )));
            }
        }
        if let Some(switcher) = &self.switcher {
            let sources: Vec<_> = self
                .sources
                .iter()
                .map(|source| source.id.as_str())
                .collect();
            let program_id = self
                .programs
                .first()
                .map_or(ProgramId::MAIN, |p| p.id.as_str());
            let players: Vec<_> = self
                .media_players
                .iter()
                .map(|player| player.id.as_str())
                .collect();
            switcher.validate(&sources, &[program_id], &players)?;
            // ADR-0113 §9: keyers are admitted at definition, on this canvas.
            switcher.validate_keyers(
                &sources,
                &[program_id],
                self.canvas.width,
                self.canvas.height,
            )?;
        }
        Ok(())
    }

    /// Ensure outputs are sane (at least one; each with a non-empty codec where a
    /// codec applies; a non-empty, unique stable id — ADR-0034 / RT-12).
    ///
    /// Output **id uniqueness** is enforced over the *resolved* ids
    /// ([`Output::id`] — the explicit operator id, or the derived
    /// [`Output::label`] for a v1/v2 output that declares none), so two outputs
    /// can never resolve to the same routing handle (an explicit id may not even
    /// collide with another output's derived label id). An explicitly-authored
    /// `id` may not be empty.
    fn validate_outputs(&self) -> Result<(), ConfigError> {
        if self.outputs.is_empty() {
            return Err(ConfigError::Validation(
                "at least one output must be declared".to_owned(),
            ));
        }
        let mut seen_ids: HashSet<String> = HashSet::with_capacity(self.outputs.len());
        let discrete: Vec<&str> = self
            .selectable_tracks()
            .into_iter()
            .filter(|t| *t != PROGRAM_TRACK)
            .collect();
        let source_ids: Vec<&str> = self.sources.iter().map(|s| s.id.as_str()).collect();
        for output in &self.outputs {
            output.validate()?;
            // Slice B (#342): the output's format and slots against the canvas
            // and its medium's slot capability.
            validate_output_format(output, &self.canvas, &discrete)?;
            // Slice F (#345): a subtitle slot's patch names a declared source.
            validate_subtitle_sources(output, &source_ids)?;
            let id = output.id();
            if !seen_ids.insert(id.clone()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate output id {id:?} (output ids must be unique)"
                )));
            }
        }
        output_format::validate_program_audio_bitrates(&self.outputs)?;
        self.validate_output_clocks()?;
        // #342 review A2: every distinct base video key is a real encoder
        // (one per distinct format and slot settings): hold the per-program
        // ceiling on the keys the engine will actually open. A document that
        // declares no format and no slots validates exactly as before.
        let declares = self
            .outputs
            .iter()
            .any(|o| o.format().is_some() || o.slots().is_some());
        let keys = if declares {
            rendition::distinct_base_video_keys(self)
        } else {
            0
        };
        if keys > rendition::MAX_VIDEO_RENDITIONS_PER_PROGRAM {
            return Err(ConfigError::Validation(format!(
                "{SLOT_FORMAT_UNSUPPORTED}: the outputs need {keys} distinct video encoders \
                 (one per distinct codec, format and settings, and one per output at its own \
                 rate); at most {} per program",
                rendition::MAX_VIDEO_RENDITIONS_PER_PROGRAM
            )));
        }
        cast_dir::validate_cast_dirs(&self.outputs)?;
        self.validate_cast_pictures()
    }

    /// The picture a cast output carries must be one a Cast receiver
    /// decodes: at most 1920x1080 at 30 fps. The picture is the output's
    /// `format` when declared, else the canvas; the rate is the canvas rate
    /// (compared exactly on the rational; per-output rates are #343).
    fn validate_cast_pictures(&self) -> Result<(), ConfigError> {
        let canvas = &self.canvas;
        let fps = canvas.fps.rational();
        let too_fast = fps.den <= 0
            || i128::from(fps.num) > i128::from(schema::CAST_MAX_FPS) * i128::from(fps.den);
        for output in &self.outputs {
            let Output::Cast { id, format, .. } = output else {
                continue;
            };
            let (width, height) = format
                .as_ref()
                .map_or((canvas.width, canvas.height), |f| (f.width, f.height));
            if width > schema::CAST_MAX_WIDTH || height > schema::CAST_MAX_HEIGHT {
                return Err(ConfigError::Validation(format!(
                    "cast output {id:?}: the picture is {width}x{height}; a Cast receiver decodes \
                     at most {}x{} at {} fps. Add [outputs.format] width = {} height = {} to this \
                     output.",
                    schema::CAST_MAX_WIDTH,
                    schema::CAST_MAX_HEIGHT,
                    schema::CAST_MAX_FPS,
                    schema::CAST_MAX_WIDTH,
                    schema::CAST_MAX_HEIGHT,
                )));
            }
            if too_fast {
                return Err(ConfigError::Validation(format!(
                    "cast output {id:?}: the canvas runs at {} fps; a Cast receiver decodes at \
                     most {}x{} at {} fps, so a cast output cannot be used on this canvas until \
                     per-output frame rates exist (#343)",
                    canvas.fps,
                    schema::CAST_MAX_WIDTH,
                    schema::CAST_MAX_HEIGHT,
                    schema::CAST_MAX_FPS,
                )));
            }
        }
        Ok(())
    }

    /// Slice C (#343, §12.6): outputs at a rate other than Program's.
    ///
    /// * the distinct non-Program rates are at most `routing.max_output_clocks`
    ///   (refused `capacity:`);
    /// * at least one Program-egress output stays at Program's rate (the
    ///   Program egress needs a binding; refused `slot-format-unsupported:`);
    /// * a persisted `[[routing.output]]` feed other than Program onto a rate
    ///   output — video, or an audio feed other than `follow`/`program` — is
    ///   refused `slot-format-unsupported:` (takes onto a rate output are a
    ///   follow-up).
    fn validate_output_clocks(&self) -> Result<(), ConfigError> {
        let mut rates: Vec<Fps> = Vec::new();
        let mut rate_outputs: Vec<String> = Vec::new();
        for output in &self.outputs {
            if let Some(fps) = output_format::output_rate(output, &self.canvas) {
                if !rates.iter().any(|r| output_format::same_rate(*r, fps)) {
                    rates.push(fps);
                }
                // Subtitle slots (slice F) are sampled on Program's bake
                // consumer at Program's cadence; a rate output does not carry
                // them yet (follow-up of #343).
                if output
                    .slots()
                    .is_some_and(|slots| !slots.subtitle.is_empty())
                {
                    return Err(ConfigError::Validation(format!(
                        "{SLOT_FORMAT_UNSUPPORTED}: output {:?} runs at its own rate; subtitle \
                         slots on a rate output are not supported yet",
                        output.id()
                    )));
                }
                rate_outputs.push(output.id());
            }
        }
        if rates.is_empty() {
            return Ok(());
        }
        let max = self.max_output_clocks();
        if rates.len() > max {
            return Err(ConfigError::Validation(format!(
                "capacity: the outputs need {} distinct output rates other than the Program's {} \
                 (one output clock each); routing.max_output_clocks allows {max}",
                rates.len(),
                self.canvas.fps
            )));
        }
        let program_rate = self.outputs.iter().any(|o| {
            output_format::is_packet_output(o)
                && output_format::output_rate(o, &self.canvas).is_none()
        });
        if !program_rate {
            return Err(ConfigError::Validation(format!(
                "{SLOT_FORMAT_UNSUPPORTED}: every output runs at a rate other than the Program's \
                 {}; keep at least one output at the Program's rate (the Program egress carries \
                 the run and rate outputs latch it)",
                self.canvas.fps
            )));
        }
        if let Some(table) = &self.routing {
            for xp in &table.output {
                if !rate_outputs.contains(&xp.output) {
                    continue;
                }
                if xp.effective_video() != VideoFeed::PROGRAM {
                    return Err(ConfigError::Validation(format!(
                        "{SLOT_FORMAT_UNSUPPORTED}: output {:?} runs at its own rate; its feed must \
                         be Program (routing another feed onto a rate output is not supported yet)",
                        xp.output
                    )));
                }
                // #343 review M2: a rate output carries the Program audio
                // (the lane fans out Program's AAC packets); any other audio
                // feed would be silently ignored, so it is refused.
                if !matches!(xp.audio, AudioFeed::Follow | AudioFeed::Program) {
                    return Err(ConfigError::Validation(format!(
                        "{SLOT_FORMAT_UNSUPPORTED}: output {:?} runs at its own rate; its audio \
                         feed must be Program (follow or program; another audio feed onto a rate \
                         output is not supported yet)",
                        xp.output
                    )));
                }
            }
        }
        Ok(())
    }

    /// Non-fatal advisories for the switcher program source (#611).
    ///
    /// A mix-effects program source that the audio routing does not carry onto
    /// the program bus (no route, `include_in_program_bus = false`, or muted)
    /// yields a silent program mix. That is valid configuration, so it is an
    /// advisory, never a load error. Surfaced like [`Self::clock_warnings`].
    #[must_use]
    pub fn program_source_warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        let Some(switcher) = &self.switcher else {
            return out;
        };
        for me in &switcher.mix_effects {
            let source = me.program_source.as_str();
            let contributes = self.audio.as_ref().is_some_and(|routing| {
                routing
                    .routes
                    .iter()
                    .any(|r| r.input_id == source && r.contributes_to_program())
            });
            if !contributes {
                out.push(format!(
                    "switcher program source {source:?} does not contribute to the program \
                     bus (no route, include_in_program_bus = false, or muted); the program \
                     mix will be silent"
                ));
            }
        }
        out
    }

    /// Non-fatal advisories (#590) for every audio route whose `gain_db` is
    /// finite but outside the window the point of use clamps to
    /// ([`AudioRoute::gain_warning`], `multiview-cli`'s mixer and output-route
    /// gain, ADR-0108 §5.5). The document still validates — the clamp is
    /// deliberate defence-in-depth, not a validated contract (an existing
    /// deployment with an out-of-range value must not fail to start) — but the
    /// substitution is made visible rather than silent. Empty when there is no
    /// `[audio]` block or every route's gain is in range.
    #[must_use]
    pub fn audio_gain_warnings(&self) -> Vec<String> {
        self.audio
            .as_ref()
            .map(AudioRouting::gain_warnings)
            .unwrap_or_default()
    }

    /// Validate the optional audio routing block (ADR-R005) and every output's
    /// audio selection against it.
    ///
    /// Enforces (in addition to [`AudioRouting::validate`] and
    /// [`OutputAudio::validate`]): a route may only reference a declared source;
    /// the discrete tracks an output selects must be the ones the routing block
    /// declares (program bus + named tracks). When the document declares no
    /// `[audio]` block, an output that nonetheless selects discrete tracks is
    /// rejected (there is nothing to select from) — an output asking only for the
    /// implicit program bus is fine.
    fn validate_audio(&self) -> Result<(), ConfigError> {
        // The selectable-track universe: the program bus is always available;
        // named discrete tracks come from the routing block (if any).
        let selectable: Vec<&str> = self.selectable_tracks();

        if let Some(routing) = &self.audio {
            let source_ids: Vec<&str> = self.sources.iter().map(|s| s.id.as_str()).collect();
            routing.validate(&source_ids, &selectable)?;
        }

        // Mix-minus returns (#1070): every excluded id is a declared source and
        // the distinct exclusion sets stay bounded. (`audio` with `slots.audio`
        // is already refused by `validate_outputs`.)
        let source_ids: Vec<&str> = self.sources.iter().map(|s| s.id.as_str()).collect();
        let mut returns: Vec<Vec<String>> = Vec::new();
        for output in &self.outputs {
            let Some(declared) = output.audio() else {
                continue;
            };
            declared.validate_exclude(&output.label(), &source_ids)?;
            let Some(set) = declared.exclusion_set() else {
                continue;
            };
            // Review F5: only an output whose programme audio is the encoded
            // programme slot can carry a return. `webrtc` / `whip_push` carry
            // no audio stream yet; NDI, AES67 and a display head read the
            // programme PCM directly. Refused rather than silently ignored.
            let unsupported = match output {
                Output::Webrtc { .. } => Some("webrtc"),
                Output::WhipPush { .. } => Some("whip_push"),
                Output::Ndi { .. } => Some("ndi"),
                Output::Aes67 { .. } => Some("aes67"),
                Output::Display { .. } => Some("display"),
                _ => None,
            };
            if let Some(kind) = unsupported {
                return Err(ConfigError::Validation(format!(
                    "output {:?}: a {kind} output cannot carry a mix-minus return (`exclude`); \
                     use an hls, ll_hls, srt, rist, rtmp, rtsp_server or cast output and \
                     its MoQ or WHEP preview (/api/v1/preview/outputs/{{id}}/moq, .../whep)",
                    output.label()
                )));
            }
            // Review F3: a return never carries an excluded source by its
            // discrete track. An explicit `tracks` selection of one is refused
            // (`auto` omits it, see [`Self::carried_audio`]).
            if declared.mode == OutputAudioMode::Tracks {
                for track in self.excluded_tracks(output) {
                    if declared.tracks.iter().any(|t| t == track) {
                        let source = self.track_excluded_by(output, track).unwrap_or_default();
                        return Err(ConfigError::Validation(format!(
                            "output {:?}: audio track {track:?} carries excluded source \
                             {source:?}; a mix-minus return cannot deliver it",
                            output.label()
                        )));
                    }
                }
            }
            if !returns.contains(&set) {
                returns.push(set);
            }
            if returns.len() > audio::MAX_MIX_MINUS_RETURNS {
                return Err(ConfigError::Validation(format!(
                    "output {:?}: more than {} distinct audio `exclude` sets",
                    output.label(),
                    audio::MAX_MIX_MINUS_RETURNS
                )));
            }
        }

        for output in &self.outputs {
            // `slots.audio`, when declared, is the output's selection (#342).
            if let Some(selection) = output.effective_audio().as_ref() {
                // Cross-check the selection against the transport's verified
                // capability matrix (ADR-R005 §4.2): reference consistency plus
                // the discrete-track count the transport can actually deliver.
                selection.validate_against_capability(
                    &output.label(),
                    &selectable,
                    output.audio_capability(),
                )?;
            }
        }

        Ok(())
    }

    /// The player strip a source id rides the program bus under: a
    /// `media_player` source rides as its player (ADR-M012); any other id is
    /// itself.
    fn audio_strip<'a>(&'a self, id: &'a str) -> &'a str {
        self.sources
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| match &s.kind {
                SourceKind::MediaPlayer { player } => Some(player.as_str()),
                _ => None,
            })
            .unwrap_or(id)
    }

    /// The excluded source (as declared in `exclude`) feeding discrete
    /// `track` of `output`, compared on the bus strip so an alias of the same
    /// player matches; `None` when the track is fed by no excluded source.
    fn track_excluded_by(&self, output: &Output, track: &str) -> Option<String> {
        let exclude = &output.audio()?.exclude;
        let routes = self.audio.as_ref()?.routes.as_slice();
        routes
            .iter()
            .filter(|r| r.target_track.as_deref() == Some(track))
            .find_map(|r| {
                let strip = self.audio_strip(&r.input_id);
                exclude
                    .iter()
                    .find(|x| self.audio_strip(x) == strip)
                    .cloned()
            })
    }

    /// The declared discrete tracks a mix-minus return `output` must never
    /// carry (#1070 review F3): those fed by one of its excluded sources,
    /// aliases resolved. Empty for an output without `exclude`.
    #[must_use]
    pub fn excluded_tracks(&self, output: &Output) -> Vec<&str> {
        let Some(routing) = self.audio.as_ref() else {
            return Vec::new();
        };
        if output.audio().is_none_or(|a| a.exclude.is_empty()) {
            return Vec::new();
        }
        let mut tracks: Vec<&str> = Vec::new();
        for route in &routing.routes {
            if let Some(track) = route.target_track.as_deref() {
                if !tracks.contains(&track) && self.track_excluded_by(output, track).is_some() {
                    tracks.push(track);
                }
            }
        }
        tracks
    }

    /// [`Output::carried_audio`] with the mix-minus rule applied: a track
    /// fed by one of the output's excluded sources is never carried (it is
    /// refused when listed explicitly, so this only omits it from `auto`).
    /// The single answer the engine and the control plane use.
    #[must_use]
    pub fn carried_audio<'a>(&self, output: &Output, declared: &[&'a str]) -> (bool, Vec<&'a str>) {
        let (program, mut tracks) = output.carried_audio(declared);
        let excluded = self.excluded_tracks(output);
        if !excluded.is_empty() {
            tracks.retain(|t| !excluded.contains(t));
        }
        (program, tracks)
    }

    /// The document-wide **selectable audio tracks**: the program bus (always
    /// available) plus every named discrete track the `[audio]` block declares.
    /// Shared by audio-selection validation and the audio-routing desugar.
    fn selectable_tracks(&self) -> Vec<&str> {
        match &self.audio {
            Some(routing) => routing.declared_tracks(),
            None => vec![PROGRAM_TRACK_NAME],
        }
    }

    /// The declared **subtitle layer** ids a subtitle crosspoint may target.
    ///
    /// Subtitle layers are overlay layers today; until a dedicated subtitle-layer
    /// model lands, every declared overlay id is an addressable layer. The
    /// desugar derives no subtitle crosspoints (legacy captions are per-source,
    /// not per-layer), so this set only gates an **explicit** routing table.
    fn subtitle_layers(&self) -> HashSet<&str> {
        self.overlays.iter().map(|o| o.id.as_str()).collect()
    }

    /// The declared **output ids** an output crosspoint may target (ADR-0034 /
    /// RT-12).
    ///
    /// Each output is addressed by its stable [`Output::id`] — the explicit
    /// operator id, or the derived [`Output::label`] for a v1/v2 output that
    /// declares none — the same string the desugar emits.
    fn output_ids(&self) -> Vec<String> {
        self.outputs.iter().map(Output::id).collect()
    }

    /// The decoupled-routing **crosspoint table** for this document (ADR-0034 /
    /// RT-4): the explicit `[routing]` table when present, otherwise the
    /// equivalent table **desugared** from the legacy `cells`/`audio`/`outputs`
    /// fields.
    ///
    /// The desugar is the load-bearing back-compat guarantee: a v1/v2 document
    /// (no `[routing]`) and its desugared v3 form solve to **identical** routing
    /// — each `[[cells]]` with a `source.input_id` becomes a
    /// [`VideoCrosspoint`]`{cell, StreamRef{input_id, Video, Best}}`; each
    /// `[audio].routes` entry an [`AudioCrosspoint`]; each `[[outputs]]` an
    /// [`OutputCrosspoint`]`{output, program:"main"}`.
    #[must_use]
    pub fn routing_table(&self) -> RoutingTable {
        match &self.routing {
            Some(table) => table.clone(),
            None => self.desugared_routing_table(),
        }
    }

    /// Derive the equivalent [`RoutingTable`] from the legacy fields (the
    /// desugar). See [`MultiviewConfig::routing_table`].
    fn desugared_routing_table(&self) -> RoutingTable {
        let mut table = RoutingTable::default();

        // VIDEO: each cell with a managed input_id → a Video/Best crosspoint.
        // A cell with only an inline (`kind`) source has no managed input id to
        // address, so it carries no crosspoint (it is not a router source).
        for cell in &self.cells {
            if let Some(input_id) = &cell.source.input_id {
                table.video.push(VideoCrosspoint {
                    cell: cell.id.clone(),
                    source: StreamRef::best(input_id.clone(), CoreStreamKind::Video),
                });
            }
        }

        // AUDIO: each declared route → an audio crosspoint, keyed by its
        // destination (the named discrete track, or the program bus when the
        // route names none), carrying the route's gain/mute. This composes with
        // the `[audio]` block (ADR-R005) — it is the per-stream view of the same
        // routing, not a second model.
        if let Some(routing) = &self.audio {
            for route in &routing.routes {
                let target = route
                    .target_track
                    .clone()
                    .unwrap_or_else(|| PROGRAM_TRACK_NAME.to_owned());
                table.audio.push(AudioCrosspoint {
                    target,
                    source: StreamRef::best(route.input_id.clone(), CoreStreamKind::Audio),
                    gain_db: route.gain_db,
                    mute: route.mute,
                });
            }
        }

        // OUTPUT: all legacy outputs carry the sole on-air program bus.
        let program = self
            .programs
            .first()
            .map_or(MAIN_PROGRAM, |p| p.id.as_str());
        for output in &self.outputs {
            table
                .output
                .push(OutputCrosspoint::program(output.id(), program));
        }

        // SUBTITLE: legacy captions are per-source (CaptionSelector), not
        // per-layer crosspoints, so the desugar derives none. An explicit
        // routing table is where per-layer subtitle breakaway is expressed.

        table
    }

    /// Validate the decoupled-routing crosspoint table (ADR-0034 / RT-4).
    ///
    /// When an explicit `[routing]` table is present it is validated against the
    /// document's declared sources/cells/tracks/layers/outputs (structural
    /// references only — `Language`/`Index` selector resolution is deferred to
    /// admission, so an unresolved language is **not** a config error), and it is
    /// checked for **consistency** with the legacy cell-bindings: a video
    /// crosspoint may not contradict a `[[cells]]` binding of the same cell
    /// (mirroring ADR-0030's rejection of an inconsistent both-populated
    /// document). An absent table desugars and is trivially consistent.
    fn validate_routing(&self) -> Result<(), ConfigError> {
        let Some(table) = &self.routing else {
            return Ok(());
        };
        let program = self
            .programs
            .first()
            .map_or(ProgramId::MAIN, |p| p.id.as_str());
        for xp in &table.output {
            if xp.program != program {
                return Err(ConfigError::Validation(format!(
                    "output {:?} references undeclared program {:?}",
                    xp.output, xp.program
                )));
            }
            self.validate_output_feed(xp)?;
        }

        let tracks = self.selectable_tracks();
        let output_ids = self.output_ids();
        let refs = RoutingRefs {
            sources: self.sources.iter().map(|s| s.id.as_str()).collect(),
            cells: self.cell_ids(),
            tracks: tracks.iter().copied().collect(),
            layers: self.subtitle_layers(),
            outputs: output_ids.iter().map(String::as_str).collect(),
        };
        table.validate(&refs)?;

        // Consistency with the legacy cell-bindings: where BOTH a `[[cells]]`
        // binding and an explicit video crosspoint name the same cell, they must
        // agree on the source input. A contradiction is the inconsistent
        // both-populated case ADR-0030 rejects.
        for xp in &table.video {
            for cell in &self.cells {
                if cell.id == xp.cell {
                    if let Some(legacy_input) = &cell.source.input_id {
                        if legacy_input != &xp.source.input_id {
                            return Err(ConfigError::Validation(format!(
                                "cell {:?} is bound to source {legacy_input:?} by [[cells]] but to \
                                 {:?} by an explicit routing crosspoint (inconsistent \
                                 both-populated document)",
                                xp.cell, xp.source.input_id
                            )));
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Validate one output crosspoint's feed (ADR-0108 §6.1): the `bus` alias
    /// agrees with `video`; a switcher bus needs a declared M/E; a source feed
    /// names a declared source; a layout feed names a non-empty layout id
    /// (resolved against the layouts library at take time); an explicit audio feed is
    /// checked by [`Self::validate_output_audio_feed`].
    fn validate_output_feed(&self, xp: &OutputCrosspoint) -> Result<(), ConfigError> {
        if let Some(video) = &xp.video {
            if xp.bus != OutputBus::Program && *video != VideoFeed::Bus(xp.bus) {
                return Err(ConfigError::Validation(format!(
                    "output {:?}: `bus` and `video` disagree (bus {:?}, video {:?})",
                    xp.output, xp.bus, video
                )));
            }
        }
        let video = xp.effective_video();
        let has_me = self
            .switcher
            .as_ref()
            .is_some_and(|s| !s.mix_effects.is_empty());
        let defines_dsk = self
            .switcher
            .as_ref()
            .is_some_and(SwitcherConfig::defines_dsk);
        match &video {
            VideoFeed::Bus(OutputBus::Program) => {}
            // ADR-0113 / slice K2a: with a downstream keyer defined, Program
            // carries DSK pixels, so Clean can no longer alias it, and the
            // pre-DSK Clean compositor is slice K2b. Refuse at boot rather
            // than route DSK pixels as "clean".
            VideoFeed::Bus(OutputBus::Clean) if defines_dsk => {
                return Err(ConfigError::Validation(format!(
                    "output {:?} selects Clean, which is unavailable while a downstream keyer \
                     is defined (clean-unavailable-with-dsk; pre-DSK Clean is not built yet)",
                    xp.output
                )));
            }
            VideoFeed::Bus(_) => {
                if !has_me {
                    return Err(ConfigError::Validation(format!(
                        "output {:?} selects a switcher bus without a declared M/E",
                        xp.output
                    )));
                }
            }
            VideoFeed::Source(id) => {
                if !self.sources.iter().any(|s| s.id == *id) {
                    return Err(ConfigError::Validation(format!(
                        "output {:?} is fed by unknown source {id:?}",
                        xp.output
                    )));
                }
            }
            // ADR-0108 slice 3: a stored layout. The layouts library lives
            // beside the document (the control plane's accepted state), so
            // existence and admissibility are checked where it is resolved:
            // at plan/take time, against the library and the running canvas.
            VideoFeed::Layout(id) => {
                if id.trim().is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "output {:?}: a layout feed needs a layout id",
                        xp.output
                    )));
                }
            }
            // A document carries logical names only. The accepted envelope
            // and the pipeline build both require the exact library owner.
            VideoFeed::Cell(address) => {
                if address.layout.trim().is_empty() || address.cell.trim().is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "output {:?}: a cell feed needs a layout id and a cell id",
                        xp.output
                    )));
                }
            }
        }
        self.validate_output_audio_feed(xp)
    }

    /// Validate an output's explicit audio feed (ADR-0108 §5.1, §5.5):
    /// `follow`, `program` and `none` always; `{ source }` names a declared
    /// source; `{ tracks }` is non-empty, has no duplicates, names only
    /// declared discrete tracks (`[audio].routes[].target_track`), and holds
    /// more than one track only where the output carries discrete tracks
    /// simultaneously (HLS/LL-HLS select one, NDI/AES67/display carry none,
    /// legacy RTMP and WebRTC carry one).
    fn validate_output_audio_feed(&self, xp: &OutputCrosspoint) -> Result<(), ConfigError> {
        match &xp.audio {
            AudioFeed::Follow | AudioFeed::Program | AudioFeed::None => Ok(()),
            AudioFeed::Source(id) => {
                if self.sources.iter().any(|s| s.id == *id) {
                    Ok(())
                } else {
                    Err(ConfigError::Validation(format!(
                        "output {:?}: audio feed names unknown source {id:?}",
                        xp.output
                    )))
                }
            }
            AudioFeed::Tracks(tracks) => {
                if tracks.is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "output {:?}: an audio `tracks` feed needs at least one track",
                        xp.output
                    )));
                }
                let declared: Vec<&str> = self
                    .audio
                    .as_ref()
                    .map(|a| {
                        a.routes
                            .iter()
                            .filter_map(|r| r.target_track.as_deref())
                            .collect()
                    })
                    .unwrap_or_default();
                for (i, track) in tracks.iter().enumerate() {
                    if !declared.contains(&track.as_str()) {
                        return Err(ConfigError::Validation(format!(
                            "output {:?}: audio feed names undeclared track {track:?} \
                             (declare it as an [audio].routes target_track)",
                            xp.output
                        )));
                    }
                    if tracks.iter().take(i).any(|t| t == track) {
                        return Err(ConfigError::Validation(format!(
                            "output {:?}: audio feed names track {track:?} twice",
                            xp.output
                        )));
                    }
                }
                if tracks.len() > 1 {
                    let capability = self
                        .outputs
                        .iter()
                        .find(|o| o.id() == xp.output)
                        .map(Output::audio_capability);
                    let simultaneous = capability.is_some_and(|c| {
                        c.delivery == TrackDelivery::Simultaneous
                            && c.discrete_capacity
                                .accepts(u32::try_from(tracks.len()).unwrap_or(u32::MAX))
                    });
                    if !simultaneous {
                        return Err(ConfigError::Validation(format!(
                            "output {:?}: this transport cannot carry {} audio tracks at once; \
                             route one track",
                            xp.output,
                            tracks.len()
                        )));
                    }
                }
                Ok(())
            }
        }
    }

    /// `routing.max_aux_canvases` (ADR-0108 §7): routed layouts composed at
    /// once; the default when the document sets none.
    #[must_use]
    pub fn max_aux_canvases(&self) -> usize {
        self.routing.as_ref().map_or(
            routing::DEFAULT_MAX_AUX_CANVASES,
            RoutingTable::max_aux_canvases,
        )
    }

    /// `routing.max_output_clocks` (#343, §12.6): distinct non-Program output
    /// rates; the default when the document sets none.
    #[must_use]
    pub fn max_output_clocks(&self) -> usize {
        self.routing.as_ref().map_or(
            routing::DEFAULT_MAX_OUTPUT_CLOCKS,
            RoutingTable::max_output_clocks,
        )
    }

    /// Every configured output's effective feed, in output order (ADR-0108):
    /// the `[[routing.output]]` entry when present, else Program with audio
    /// `follow` (exactly today's behaviour).
    #[must_use]
    pub fn output_feeds(&self) -> Vec<OutputCrosspoint> {
        let program = self
            .programs
            .first()
            .map_or(MAIN_PROGRAM, |p| p.id.as_str());
        let explicit = self.routing.as_ref().map(|t| t.output.as_slice());
        self.outputs
            .iter()
            .map(|output| {
                let id = output.id();
                explicit
                    .and_then(|rows| rows.iter().find(|xp| xp.output == id))
                    .cloned()
                    .unwrap_or_else(|| OutputCrosspoint::program(id, program))
            })
            .collect()
    }

    /// Validate the optional placement policy block (ADR-0018): reserve-headroom
    /// in range, weights non-negative, migration policy sane. Absent ⇒ the
    /// engine's conservative built-in defaults apply (nothing to validate).
    fn validate_placement(&self) -> Result<(), ConfigError> {
        if let Some(placement) = &self.placement {
            placement.validate()?;
        }
        Ok(())
    }

    /// The set of declared cell ids, for reference validation.
    fn cell_ids(&self) -> HashSet<&str> {
        self.cells.iter().map(|c| c.id.as_str()).collect()
    }

    /// Validate probes: each is internally consistent, ids are unique, and every
    /// watched cell resolves to a declared cell.
    fn validate_probes(&self) -> Result<(), ConfigError> {
        let cells = self.cell_ids();
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.probes.len());
        for probe in &self.probes {
            probe.validate()?;
            if !seen.insert(probe.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate probe id {:?}",
                    probe.id
                )));
            }
            if !cells.contains(probe.cell.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "probe {:?} watches unknown cell {:?}",
                    probe.id, probe.cell
                )));
            }
        }
        Ok(())
    }

    /// Validate tally profiles: each is internally consistent, ids are unique,
    /// and every index→cell mapping resolves to a declared cell.
    fn validate_tally_profiles(&self) -> Result<(), ConfigError> {
        let cells = self.cell_ids();
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.tally_profiles.len());
        for profile in &self.tally_profiles {
            profile.validate()?;
            if !seen.insert(profile.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate tally profile id {:?}",
                    profile.id
                )));
            }
            for rule in &profile.index_cells {
                if !cells.contains(rule.cell.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "tally profile {:?} maps index {} to unknown cell {:?}",
                        profile.id, rule.index, rule.cell
                    )));
                }
            }
        }
        Ok(())
    }

    /// Validate salvos: each is internally consistent, ids are unique, and every
    /// referenced cell/source resolves.
    fn validate_salvos(&self) -> Result<(), ConfigError> {
        let cells = self.cell_ids();
        let sources: HashSet<&str> = self.sources.iter().map(|s| s.id.as_str()).collect();
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.salvos.len());
        for salvo in &self.salvos {
            salvo.validate()?;
            if !seen.insert(salvo.id.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate salvo id {:?}",
                    salvo.id
                )));
            }
            for recall in &salvo.sources {
                if !cells.contains(recall.cell.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "salvo {:?} rebinds unknown cell {:?}",
                        salvo.id, recall.cell
                    )));
                }
                if !sources.contains(recall.input_id.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "salvo {:?} binds unknown source {:?}",
                        salvo.id, recall.input_id
                    )));
                }
            }
            for recall in &salvo.tally {
                if !cells.contains(recall.cell.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "salvo {:?} sets tally on unknown cell {:?}",
                        salvo.id, recall.cell
                    )));
                }
            }
            for recall in &salvo.umd {
                if !cells.contains(recall.cell.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "salvo {:?} sets umd on unknown cell {:?}",
                        salvo.id, recall.cell
                    )));
                }
            }
            self.validate_salvo_patch(salvo, &sources)?;
        }
        Ok(())
    }

    /// A patch salvo's document references (#308): every `{source}` is a
    /// declared source and every mixer destination a declared input of a
    /// declared M/E. Output API ids and stored layouts are not part of this
    /// document (the control plane assigns output ids; layouts live in the
    /// layouts library): `PUT /salvos/{id}` checks them against the accepted
    /// state, and a take re-checks everything.
    fn validate_salvo_patch(
        &self,
        salvo: &Salvo,
        sources: &HashSet<&str>,
    ) -> Result<(), ConfigError> {
        for xp in &salvo.patch {
            if let PatchSourceSpec::Source { id, .. } | PatchSourceSpec::AudioRoute { id, .. } =
                &xp.source
            {
                if !sources.contains(id.as_str()) {
                    return Err(ConfigError::Validation(format!(
                        "salvo {:?} patches unknown source {id:?}",
                        salvo.id
                    )));
                }
            }
            let (Some(me), Some(input)) = (&xp.destination.mixer, xp.destination.input) else {
                continue;
            };
            let declared = self
                .switcher
                .as_ref()
                .and_then(|s| s.mix_effects.iter().find(|m| m.id == *me))
                .is_some_and(|m| m.inputs.iter().any(|i| i.number == input));
            if !declared {
                return Err(ConfigError::Validation(format!(
                    "salvo {:?} patches undeclared mixer input {me}.in{input}",
                    salvo.id
                )));
            }
        }
        Ok(())
    }

    /// Validate video walls: ids unique across walls, and each passes the core
    /// wall invariants.
    fn validate_walls(&self) -> Result<(), ConfigError> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.walls.len());
        for wall in &self.walls {
            if !seen.insert(wall.name.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "duplicate wall name {:?}",
                    wall.name
                )));
            }
            wall.validate()?;
        }
        Ok(())
    }
}

/// Map a schema fit token onto the core [`FitMode`] (defaulting to `Contain`).
///
/// The schema vocabulary (`fill`/`contain`/`cover`/`none`/`scale_down`) is the
/// CSS `object-fit` set; the core model carries the three blend-relevant modes,
/// so `none`/`scale_down` (which letterbox without stretching) map to
/// [`FitMode::Contain`].
fn parse_fit(fit: Option<&str>) -> FitMode {
    match fit {
        Some("cover") => FitMode::Cover,
        Some("fill") => FitMode::Fill,
        _ => FitMode::Contain,
    }
}

/// Validate an HTTP header value carried in config: non-empty, printable
/// (no control characters, so no CR/LF), at most 1 KiB.
fn validate_header_value(v: &str) -> Result<(), String> {
    if v.is_empty() {
        return Err("must not be empty".to_owned());
    }
    if v.len() > 1024 {
        return Err("must be at most 1024 bytes".to_owned());
    }
    if v.chars().any(char::is_control) {
        return Err("must be printable (no CR/LF or control characters)".to_owned());
    }
    Ok(())
}

impl Source {
    /// Validate the optional `events.automation` rule bounds (ADR-0183).
    fn validate_automation(&self) -> Result<(), ConfigError> {
        if let Some(rule) = self.events.as_ref().and_then(|e| e.automation.as_ref()) {
            rule.validate(&self.id).map_err(|e| {
                ConfigError::Validation(format!("source {:?} events.automation: {e}", self.id))
            })?;
        }
        Ok(())
    }

    /// Provenance block and HLS request-header checks (IPTV-ORG, ADR-M015).
    fn validate_origin_and_headers(&self) -> Result<(), ConfigError> {
        if let Some(origin) = &self.origin {
            if origin.provider.trim().is_empty() || origin.provider.len() > 64 {
                return Err(ConfigError::Validation(format!(
                    "source {:?} origin.provider must be 1..=64 characters",
                    self.id
                )));
            }
        }
        if let SourceKind::Hls {
            user_agent,
            referrer,
            ..
        } = &self.kind
        {
            for (name, value) in [("user_agent", user_agent), ("referrer", referrer)] {
                if let Some(v) = value {
                    validate_header_value(v).map_err(|e| {
                        ConfigError::Validation(format!("source {:?} {name}: {e}", self.id))
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Validate this source's per-item semantics — the same checks
    /// [`MultiviewConfig::validate`] applies per source (id non-empty, GPU pin,
    /// solid hex colour, clock timezone bounds). Document-level rules
    /// (id uniqueness, cell references) remain on the document.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] naming the violated rule.
    #[allow(clippy::too_many_lines)]
    // reason: one exhaustive per-kind match (every SourceKind must be classified
    // here, so a new kind cannot skip validation); splitting it would hide that.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.id.is_empty() {
            return Err(ConfigError::Validation(
                "a source has an empty id".to_owned(),
            ));
        }
        graphics_kind_refs(&self.id, &self.kind)?;
        if let Some(pin) = &self.gpu_pin {
            pin.validate().map_err(|e| {
                ConfigError::Validation(format!("source {:?} gpu_pin: {e}", self.id))
            })?;
        }
        self.validate_automation()?;
        self.validate_origin_and_headers()?;
        if let Some(iso) = &self.iso {
            recording::validate_iso(&self.id, iso, &self.kind)?;
        }
        match &self.kind {
            SourceKind::Solid { color } => {
                if parse_hex_color(color).is_none() {
                    return Err(ConfigError::Validation(format!(
                        "source {:?}: solid color {color:?} is not a #RGB / #RRGGBB hex color",
                        self.id
                    )));
                }
            }
            SourceKind::Clock {
                timezone,
                tz_offset_minutes,
                ..
            } => {
                match timezone {
                    // An IANA zone is authoritative (DST-resolved at render); it
                    // must be a known id. The fixed `tz_offset_minutes` is ignored
                    // when a zone is set, so its range is NOT checked here (a
                    // both-present clock warns via `clock_warnings`, never errors).
                    Some(tz) => {
                        if multiview_overlay::clock::parse_tz(tz).is_none() {
                            return Err(ConfigError::Validation(format!(
                                "source {:?}: timezone {tz:?} is not a known IANA timezone id \
                                 (e.g. \"Australia/Sydney\", \"America/New_York\", \"UTC\")",
                                self.id
                            )));
                        }
                    }
                    // No zone ⇒ the fixed offset is authoritative; range-check it.
                    None => {
                        if !(-720..=840).contains(tz_offset_minutes) {
                            return Err(ConfigError::Validation(format!(
                                "source {:?}: clock tz_offset_minutes {tz_offset_minutes} is out \
                                 of range (real UTC offsets span -720..=840)",
                                self.id
                            )));
                        }
                    }
                }
            }
            SourceKind::Webrtc { token, .. } => {
                // The WHIP endpoint URL is derived from the source id
                // (ADR-T014 §1), so only the bearer needs a structural check:
                // an authored-but-empty token is a misconfiguration, not
                // "no token" (omit the field to require a Write-scope API key
                // — publishing is never anonymous).
                if matches!(token.as_deref(), Some("")) {
                    return Err(ConfigError::Validation(format!(
                        "source {:?}: webrtc token, when set, must be non-empty (omit `token` \
                         to require a Write-scope API key instead — ADR-T014)",
                        self.id
                    )));
                }
            }
            SourceKind::Moq { token, lead_ms, .. } => {
                if !schema::MOQ_LEAD_MS_RANGE.contains(lead_ms) {
                    return Err(ConfigError::Validation(format!(
                        "source {:?}: moq lead_ms {lead_ms} is outside {}..={} ms",
                        self.id,
                        schema::MOQ_LEAD_MS_RANGE.start(),
                        schema::MOQ_LEAD_MS_RANGE.end()
                    )));
                }
                // The ingest URL is derived from the source id and leased per
                // publish; only the optional bearer needs a structural check.
                if matches!(token.as_deref(), Some("")) {
                    return Err(ConfigError::Validation(format!(
                        "source {:?}: moq token, when set, must be non-empty (omit `token` \
                         to require a Write-scope API key or an account session instead)",
                        self.id
                    )));
                }
            }
            SourceKind::Timer {
                target,
                on_target,
                ..
            } => validate_timer_source(&self.id, target, *on_target)?,
            // RIST (ADR-0095): the typed options validate structurally here — a
            // non-empty bonding list is rejected on the Tier-0 build (FFmpeg's
            // protocol is single-peer; honest capability reporting, never a
            // silent single-link), and an encryption block must carry a
            // non-empty secret_ref. The URL's reachability is a runtime concern.
            SourceKind::Rist { rist, .. } => {
                if let Some(opts) = rist {
                    validate_rist_options(&self.id, opts)?;
                }
            }
            // SRT (ADR-0039): the typed options validate structurally here —
            // stream-id 512-byte cap + passphrase-reference consistency; the
            // URL's reachability is a runtime concern.
            SourceKind::Srt { srt: Some(opts), .. } => validate_srt_options(&self.id, opts)?,
            SourceKind::Device { .. } => validate_device_kind(&self.id, &self.kind)?,
            // Network/synthetic kinds carry no kind-specific field that can be
            // validated structurally here (a URL's reachability is a runtime
            // concern, not a config one). The `youtube` URL is resolved at
            // ingest by an external `yt-dlp` (ADR-0015), so like the other URL
            // kinds it is accepted as-is at config time.
            SourceKind::Bars
            | SourceKind::Weather { .. }
            | SourceKind::Graphic { .. }
            | SourceKind::GraphicsChannel { .. }
            | SourceKind::Rtsp { .. }
            | SourceKind::Hls { .. }
            | SourceKind::Youtube { .. }
            | SourceKind::Ts { .. }
            | SourceKind::Srt { srt: None, .. }
            | SourceKind::Rtmp { .. }
            | SourceKind::Ndi { .. }
            | SourceKind::File { .. }
            // The `still` asset ref and `media_player` channel ref are resolved
            // against `media_library` / `media_players` at the document level
            // (`MultiviewConfig::validate_media`), not per-source — there are no
            // per-source structural fields to check here.
            | SourceKind::Still { .. }
            | SourceKind::MediaPlayer { .. }
            // AES67's binding (SDP / multicast group / PTP domain) is a runtime
            // ingest concern, like the network URL kinds — accepted as authored.
            | SourceKind::Aes67 { .. } => {}
        }
        self.validate_presentation()?;
        Ok(())
    }

    /// Structural validation for the presentation-only blocks (EPG and IPTV
    /// playlist metadata) — a separate helper to keep [`Source::validate`]
    /// readable.
    ///
    /// Both blocks are ordinary authored config, checked here so document-level
    /// `validate()` covers them; neither participates in media identity or the
    /// ingest path.
    fn validate_presentation(&self) -> Result<(), ConfigError> {
        if let Some(epg) = &self.epg {
            epg.validate(&self.id)?;
        }
        if let Some(metadata) = &self.playlist_metadata {
            metadata.validate(&self.id)?;
        }
        Ok(())
    }

    /// Non-fatal advisories for this source's clock configuration (empty for a
    /// non-clock source or a clock with no conflicts).
    ///
    /// The one current advisory: when a clock sets **both** `timezone` (IANA) and
    /// `tz_offset_minutes`, the IANA zone wins (DST-correct per instant) and the
    /// fixed offset is ignored — both-present is legal, never an error.
    ///
    /// Surfacing: `multiview validate` renders each advisory as a `WARN` line in
    /// its report, and `multiview run` emits each via `tracing::warn!` at startup
    /// (both through the cli's `config_warnings` collector). The control API's
    /// typed validation rejects invalid bodies but carries no warnings channel,
    /// so advisories are not part of REST responses today.
    #[must_use]
    pub fn clock_warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let SourceKind::Clock {
            timezone: Some(tz),
            tz_offset_minutes,
            ..
        } = &self.kind
        {
            if *tz_offset_minutes != 0 {
                out.push(format!(
                    "source {:?}: both timezone ({tz:?}) and tz_offset_minutes \
                     ({tz_offset_minutes}) are set; timezone wins (DST-correct) and \
                     tz_offset_minutes is ignored",
                    self.id
                ));
            }
        }
        out
    }
}

impl Output {
    /// Validate this output's per-item semantics — the same checks
    /// [`MultiviewConfig::validate`] applies per output (non-empty codec where
    /// the kind carries one, non-empty explicit id, GPU pin). Document-level
    /// rules (id uniqueness, audio track resolution) remain on the document.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] naming the violated rule.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let codec = match self {
            Output::RtspServer { codec, .. }
            | Output::LlHls { codec, .. }
            | Output::Hls { codec, .. }
            | Output::Rtmp { codec, .. }
            | Output::Srt { codec, .. }
            | Output::Rist { codec, .. }
            | Output::Webrtc { codec, .. }
            | Output::WhipPush { codec, .. }
            | Output::Cast { codec, .. } => Some(codec),
            // NDI carries a channel-map, AES67 sends raw PCM, and a display
            // head scans out raw frames — none has a (video) codec to validate.
            Output::Ndi { .. } | Output::Aes67 { .. } | Output::Display { .. } => None,
        };
        if let Some(codec) = codec {
            if codec.is_empty() {
                return Err(ConfigError::Validation(
                    "an output declares an empty codec".to_owned(),
                ));
            }
        }
        if let Some(explicit) = self.explicit_id() {
            if explicit.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "output {:?} declares an empty id",
                    self.label()
                )));
            }
        }
        if let Some(pin) = self.gpu_pin() {
            pin.validate()
                .map_err(|e| ConfigError::Validation(format!("output gpu_pin: {e}")))?;
        }
        if let Output::Display {
            connector,
            mode,
            forced_mode,
            ..
        } = self
        {
            validate_display_output(connector, mode.as_ref(), forced_mode.as_ref())?;
        }
        // RIST push options (bonding rejection + PSK secret_ref) are validated
        // by the same shared helper the `rist` source uses (ADR-0095 §4).
        if let Output::Rist {
            rist: Some(opts), ..
        } = self
        {
            validate_rist_options(&self.label(), opts)?;
        }
        // SRT push options (stream-id cap + passphrase-reference consistency) are
        // validated by the same shared helper the `srt` source uses (ADR-0039 §2).
        if let Output::Srt {
            srt: Some(opts), ..
        } = self
        {
            validate_srt_options(&self.label(), opts)?;
        }
        // Per-output metadata (ADR-0088): reject contradictions only
        // (service_id range, ISO-639-2 language). An unsupported-but-harmless
        // field degrades to a visible `Dropped` in `Output::metadata_plan`, not
        // an error.
        if let Some(metadata) = self.metadata() {
            metadata.validate(&self.label())?;
        }
        // Per-output orientation (ADR-0089): reject `mode = "tag"` on a
        // transport that carries no display-rotation tag (MPEG-TS/RTSP/NDI);
        // `auto`/`pixels`/flip are always valid.
        if let Some(orientation) = self.orientation() {
            orientation.validate(&self.label(), self.orientation_tag_capability())?;
        }
        if let Some(program) = self.program() {
            recording::validate_program(&self.id(), program)?;
        }
        self.validate_cast_rules()?;
        self.validate_webrtc_rules()
    }

    /// The cast-kind-specific per-item rules (ADR-0111): the id is 1 to 64
    /// characters of `[A-Za-z0-9_-]` (it names a directory and an API
    /// resource), the codec (and a declared video slot's codec) is H.264,
    /// and an authored `dir` is not empty. The picture limit is a
    /// document-level rule ([`MultiviewConfig::validate`]).
    fn validate_cast_rules(&self) -> Result<(), ConfigError> {
        let Output::Cast { id, codec, dir, .. } = self else {
            return Ok(());
        };
        let id_ok = (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !id_ok {
            return Err(ConfigError::Validation(format!(
                "cast output id {id:?} must be 1 to 64 characters of letters, digits, '_' or '-'"
            )));
        }
        let not_h264 = |codec: &str| {
            ConfigError::Validation(format!(
                "cast output {id:?}: codec {codec:?} is not supported: a cast output needs \"h264\""
            ))
        };
        if rendition::RenditionVideoCodec::parse(codec)
            != Some(rendition::RenditionVideoCodec::H264)
        {
            return Err(not_h264(codec));
        }
        // A declared video slot names the encoded codec (it wins over
        // `codec`), so it must be H.264 too (encoder names included).
        if let Some(slot_codec) = self.video_slot0().and_then(|slot| slot.codec.as_deref()) {
            if output_format::CodecFamily::of(slot_codec) != Some(output_format::CodecFamily::H264)
            {
                return Err(not_h264(slot_codec));
            }
        }
        if matches!(dir.as_deref(), Some("")) {
            return Err(ConfigError::Validation(format!(
                "cast output {id:?}: dir, when set, must be non-empty (omit `dir` for the \
                 default <state dir>/cast/{id})"
            )));
        }
        Ok(())
    }

    /// The WebRTC-kind-specific rules (ADR-0049): `codec = "h264"` is the only
    /// v1 value (the variant names a program rendition to consume, never an
    /// encode to spawn), a WHEP output needs at least one viewer slot, a
    /// `whip_push` destination must be an `http(s)` URL (https recommended),
    /// and an authored bearer token may not be empty.
    fn validate_webrtc_rules(&self) -> Result<(), ConfigError> {
        match self {
            Output::Webrtc {
                max_viewers,
                token,
                codec,
                ..
            } => {
                Self::validate_webrtc_codec(&self.label(), codec)?;
                if *max_viewers == 0 {
                    return Err(ConfigError::Validation(format!(
                        "output {:?}: max_viewers must be >= 1 (ADR-0049 defaults to 8)",
                        self.label()
                    )));
                }
                Self::validate_webrtc_token(&self.label(), token.as_deref())
            }
            Output::WhipPush {
                url, token, codec, ..
            } => {
                Self::validate_webrtc_codec(&self.label(), codec)?;
                Self::validate_whip_push_url(&self.label(), url)?;
                Self::validate_webrtc_token(&self.label(), token.as_deref())
            }
            // The non-WebRTC kinds carry none of these fields.
            Output::RtspServer { .. }
            | Output::LlHls { .. }
            | Output::Hls { .. }
            | Output::Ndi { .. }
            | Output::Rtmp { .. }
            | Output::Srt { .. }
            | Output::Rist { .. }
            | Output::Aes67 { .. }
            | Output::Display { .. }
            | Output::Cast { .. } => Ok(()),
        }
    }

    /// Reject any WebRTC output codec other than `"h264"` (the only v1 value,
    /// ADR-0049: the field names an existing program rendition to consume).
    fn validate_webrtc_codec(label: &str, codec: &str) -> Result<(), ConfigError> {
        // The shared empty-codec rule already fired in `validate`; this names
        // the v1 constraint precisely for a present-but-unsupported value.
        if codec.is_empty() || codec == "h264" {
            return Ok(());
        }
        Err(ConfigError::Validation(format!(
            "output {label:?}: codec {codec:?} is not supported — v1 WebRTC outputs consume an \
             existing \"h264\" program rendition (a rendition to consume, not an encode to \
             spawn; ADR-0049)"
        )))
    }

    /// Reject an authored-but-empty WebRTC bearer token (omit the field to
    /// require an API key instead).
    fn validate_webrtc_token(label: &str, token: Option<&str>) -> Result<(), ConfigError> {
        if matches!(token, Some("")) {
            return Err(ConfigError::Validation(format!(
                "output {label:?}: token, when set, must be non-empty (omit `token` to require \
                 an API key instead)"
            )));
        }
        Ok(())
    }

    /// Reject a `whip_push` destination that is not an `http(s)` URL with a
    /// host. `https` is recommended (the push client follows redirects
    /// https-only and aborts on a plaintext downgrade, ADR-0049); plain `http`
    /// still validates. IPv6 literals are bracketed
    /// (`https://[2001:db8::15]:8443/whip/pgm1`, ADR-0042).
    fn validate_whip_push_url(label: &str, url: &str) -> Result<(), ConfigError> {
        // Schemes are case-insensitive (RFC 3986 §3.1).
        let rest = ["https://", "http://"].iter().find_map(|scheme| {
            url.get(..scheme.len())
                .filter(|prefix| prefix.eq_ignore_ascii_case(scheme))
                .and_then(|_| url.get(scheme.len()..))
        });
        match rest {
            Some(authority) if !authority.is_empty() && !authority.starts_with('/') => Ok(()),
            Some(_) => Err(ConfigError::Validation(format!(
                "output {label:?}: whip_push url {url:?} has no host — expected e.g. \
                 \"https://[2001:db8::15]:8443/whip/pgm1\""
            ))),
            None => Err(ConfigError::Validation(format!(
                "output {label:?}: whip_push url {url:?} must be an http(s) URL (https \
                 recommended) addressing an RFC 9725 WHIP endpoint, e.g. \
                 \"https://[2001:db8::15]:8443/whip/pgm1\""
            ))),
        }
    }
}

/// Validate an [`Output::Display`]'s connector + mode block (ADR-0044):
/// non-empty connector, `mode`/`forced_mode` mutual exclusion (an explicit
/// EDID override and an EDID-less forced timing are contradictory requests),
/// and a structurally sound [`DisplayModeSpec`] wherever one is given.
/// Validate a [`crate::schema::RistOptions`] block (shared by the `rist` source
/// and the `rist` push output).
///
/// Tier-0 (`FFmpeg` `rist://`) honest capability reporting (ADR-0095 §4):
/// - a **non-empty `bonding`** list is rejected with a clear error — bonding is
///   genuinely unreachable through `FFmpeg`'s single-peer protocol (it is the
///   Tier-2 direct-FFI feature), so it is never silently single-linked;
/// - an **encryption block** must carry a non-empty `secret_ref` (`PSK`
///   requested with no key reference is a misconfiguration).
fn validate_rist_options(
    owner: &str,
    opts: &crate::schema::RistOptions,
) -> Result<(), ConfigError> {
    if !opts.bonding.is_empty() {
        return Err(ConfigError::Validation(format!(
            "rist {owner:?}: bonding/load-sharing ({} peer(s)) requires the `rist` direct-FFI \
             build (Tier-2); the Tier-0 FFmpeg `rist://` path is single-link only — remove the \
             `bonding` list or build the direct-FFI leaf (ADR-0095)",
            opts.bonding.len()
        )));
    }
    if let Some(enc) = &opts.encryption {
        if enc.secret_ref.trim().is_empty() {
            return Err(ConfigError::Validation(format!(
                "rist {owner:?}: encryption is configured but secret_ref is empty (the PSK is a \
                 secret-manager reference, e.g. `op://…` or `env:VAR`; it is never a plaintext key)"
            )));
        }
    }
    Ok(())
}

/// Dispatch a [`SourceKind::Device`] to [`validate_device_source`].
fn validate_device_kind(owner: &str, kind: &SourceKind) -> Result<(), ConfigError> {
    if let SourceKind::Device {
        device,
        size,
        fps,
        pixel_format,
        ..
    } = kind
    {
        validate_device_source(
            owner,
            device,
            size.as_deref(),
            fps.as_deref(),
            pixel_format.as_deref(),
        )?;
    }
    Ok(())
}

/// Structural validation of a local capture device source: a non-empty device,
/// `WIDTHxHEIGHT` size, an exact positive rational fps (never a float), and a
/// plain pixel-format token. Device presence/permission is a runtime concern.
fn validate_device_source(
    owner: &str,
    device: &str,
    size: Option<&str>,
    fps: Option<&str>,
    pixel_format: Option<&str>,
) -> Result<(), ConfigError> {
    let bad = |what: &str| ConfigError::Validation(format!("source {owner:?}: device {what}"));
    if device.trim().is_empty() || device.contains(':') || device.contains('\0') {
        return Err(bad("must be a non-empty index or name without ':'"));
    }
    // avfoundation reads a leading "none" as "no video device", and its index
    // range continues past the cameras into screen capture ("Capture screen N").
    // A device source is a camera/capture card: refuse both.
    if device.eq_ignore_ascii_case("none")
        || device.to_ascii_lowercase().starts_with("capture screen")
    {
        return Err(bad(
            "must name a camera or capture card, not \"none\" or a screen",
        ));
    }
    if let Some(size) = size {
        let ok = size.split_once('x').is_some_and(|(w, h)| {
            w.parse::<u32>().is_ok_and(|w| (16..=16384).contains(&w))
                && h.parse::<u32>().is_ok_and(|h| (16..=16384).contains(&h))
        });
        if !ok {
            return Err(bad("size must be WIDTHxHEIGHT (16..=16384)"));
        }
    }
    if let Some(fps) = fps {
        let ok = match fps.split_once('/') {
            Some((n, d)) => match (n.parse::<u32>(), d.parse::<u32>()) {
                (Ok(n), Ok(d)) if n > 0 && d > 0 => n / d <= 1000,
                _ => false,
            },
            None => fps.parse::<u32>().is_ok_and(|n| (1..=1000).contains(&n)),
        };
        if !ok {
            return Err(bad(
                "fps must be an exact rational like 30000/1001 or an integer",
            ));
        }
    }
    if let Some(pf) = pixel_format {
        if pf.is_empty() || !pf.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(bad("pixel_format must be a plain token such as nv12"));
        }
    }
    Ok(())
}

/// Validate a [`crate::schema::SrtOptions`] block (shared by the `srt` source and
/// the `srt` push output).
///
/// Admission-time structural checks only — never the data plane (ADR-0039 §2):
/// - the stream id is capped at SRT's 512-byte protocol limit;
/// - `oheadbw_pct` is inside SRT `SRTO_OVERHEADBW`'s `5..=100` percent range;
/// - `maxbw` is at or above SRT `SRTO_MAXBW`'s `-1` (unlimited) sentinel;
/// - an `encryption` block must name a real cipher (`key_length != none`) and
///   carry a non-empty `passphrase_ref` — the passphrase is a secret-manager
///   reference, never a plaintext key in config (ADR-0039 §5).
///
/// Latency is carried as exact milliseconds; the `FFmpeg` `×1000` µs conversion is
/// the SRT-2 wiring boundary, not a config concern. The two timeouts are `u32`
/// milliseconds (negatives are unrepresentable; libsrt documents no other range).
/// Conflicting `listener`/`mode` combinations are rejected at admission.
fn validate_srt_options(owner: &str, opts: &crate::schema::SrtOptions) -> Result<(), ConfigError> {
    if let (Some(mode), Some(listener)) = (opts.mode, opts.listener) {
        if (mode == crate::schema::SrtMode::Listener) != listener {
            return Err(ConfigError::Validation(format!(
                "srt {owner:?}: listener = {listener} conflicts with mode = {mode:?}"
            )));
        }
    }
    if let Some(stream_id) = &opts.stream_id {
        let max = crate::schema::SrtOptions::STREAM_ID_MAX_BYTES;
        if stream_id.len() > max {
            return Err(ConfigError::Validation(format!(
                "srt {owner:?}: stream_id is {} bytes, exceeding SRT's {max}-byte limit",
                stream_id.len()
            )));
        }
    }
    if let Some(pct) = opts.oheadbw_pct {
        if !(5..=100).contains(&pct) {
            return Err(ConfigError::Validation(format!(
                "srt {owner:?}: oheadbw_pct = {pct} is outside SRT's 5..=100 percent range \
                 (`SRTO_OVERHEADBW`; libsrt's default is 25)"
            )));
        }
    }
    if let Some(maxbw) = opts.maxbw {
        if maxbw < -1 {
            return Err(ConfigError::Validation(format!(
                "srt {owner:?}: maxbw = {maxbw} is invalid — SRT `SRTO_MAXBW` is bytes per \
                 second, `0` means auto/relative to the input rate and `-1` means unlimited"
            )));
        }
    }
    if let Some(enc) = &opts.encryption {
        if enc.key_length == crate::schema::SrtKeyLength::None {
            return Err(ConfigError::Validation(format!(
                "srt {owner:?}: encryption is configured with key_length = \"none\" — omit the \
                 `encryption` block for an unencrypted link"
            )));
        }
        if enc.passphrase_ref.trim().is_empty() {
            return Err(ConfigError::Validation(format!(
                "srt {owner:?}: encryption is configured but passphrase_ref is empty (the \
                 passphrase is a secret-manager reference, e.g. `op://…` or `env:VAR`; it is \
                 never a plaintext key)"
            )));
        }
    }
    Ok(())
}

fn validate_display_output(
    connector: &str,
    mode: Option<&DisplayModeSpec>,
    forced_mode: Option<&DisplayModeSpec>,
) -> Result<(), ConfigError> {
    if connector.trim().is_empty() {
        return Err(ConfigError::Validation(
            "output display: connector must not be empty (use \"auto\" for the first \
             connected connector)"
                .to_owned(),
        ));
    }
    if mode.is_some() && forced_mode.is_some() {
        return Err(ConfigError::Validation(format!(
            "output \"display {connector}\": `mode` and `forced_mode` are mutually \
             exclusive (`mode` overrides among EDID modes; `forced_mode` is the \
             CVT-RB timing for an EDID-less head)"
        )));
    }
    for (field, spec) in [("mode", mode), ("forced_mode", forced_mode)] {
        let Some(spec) = spec else { continue };
        if spec.width == 0 {
            return Err(ConfigError::Validation(format!(
                "output \"display {connector}\": {field}.width must be positive"
            )));
        }
        if spec.height == 0 {
            return Err(ConfigError::Validation(format!(
                "output \"display {connector}\": {field}.height must be positive"
            )));
        }
        let refresh = spec.refresh.rational();
        if !refresh.is_valid() || refresh.num <= 0 || refresh.den <= 0 {
            return Err(ConfigError::Validation(format!(
                "output \"display {connector}\": {field}.refresh must be a positive \
                 exact rational (e.g. \"60000/1001\"), got {refresh:?}"
            )));
        }
    }
    Ok(())
}

/// Explicit finite platform-measured preview admission.
pub mod preview_ladder;
/// Timer-source structural checks (ADR-0047 §5.2): the target must parse and
/// `recur` is only valid on a recurring time-of-day target.
fn validate_timer_source(
    id: &str,
    target: &crate::timer::TimerTarget,
    on_target: crate::timer::TimerOnTarget,
) -> Result<(), ConfigError> {
    target
        .validate()
        .map_err(|e| ConfigError::Validation(format!("source {id:?}: {e}")))?;
    // `recur` is only meaningful for a recurring time-of-day target; reject it
    // on a `date_time` or a non-recurring time-of-day so the configuration is
    // unambiguous (it would otherwise silently degrade to `hold`).
    if matches!(on_target, crate::timer::TimerOnTarget::Recur)
        && !matches!(
            target,
            crate::timer::TimerTarget::TimeOfDay {
                recur_daily: true,
                ..
            }
        )
    {
        return Err(ConfigError::Validation(format!(
            "source {id:?}: on_target = \"recur\" requires a time_of_day target \
             with recur_daily = true"
        )));
    }
    Ok(())
}
