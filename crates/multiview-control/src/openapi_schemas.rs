//! `OpenAPI` schema mirrors for the `multiview-core` alarm value types
//! (feature `openapi`).
//!
//! The alarm REST surface returns the `serde`-serialised
//! [`multiview_core::alarm::AlarmRecord`] verbatim. That type lives in the frozen
//! `multiview-core` crate and deliberately carries no `utoipa::ToSchema` derive (it
//! has no web dependency), so this module owns the **`OpenAPI` contract** for the
//! alarm body: a set of `ToSchema` structs/enums whose serde shapes match the
//! core types field-for-field and tag-for-tag.
//!
//! These types are used **only** to describe the schema in the generated
//! `OpenAPI` document — the handlers serialise the real core types. A round-trip
//! test (`tests/alarms.rs`) pins the two shapes together so they cannot drift.
// `large_stack_arrays`: the `utoipa::ToSchema` derive on a large tagged enum
// (`OutputBodyDoc` — every output kind × its fields, including the OUTMETA
// `metadata`/`orientation` mirrors) expands to a const array of schema entries
// that crosses clippy's 16 KiB stack-array threshold. Every type in this module
// is an OpenAPI documentation mirror evaluated once at spec generation
// (`xtask gen-openapi`), never on a request/data path — the array lives in the
// derive's generated builder, not runtime code. Scoped to this doc-only module.
#![allow(clippy::large_stack_arrays)]
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// `OpenAPI` mirror of [`multiview_core::alarm::PerceivedSeverity`] (X.733).
///
/// Serde-equivalent: a unit enum rendered as its `PascalCase` variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub enum PerceivedSeverityDoc {
    /// The condition has cleared (or never fired): no active alarm.
    Cleared,
    /// Severity could not be determined.
    Indeterminate,
    /// A warning: a potential or impending problem.
    Warning,
    /// Minor: a non-service-affecting fault.
    Minor,
    /// Major: a service-affecting fault requiring urgent attention.
    Major,
    /// Critical: a service-affecting fault requiring immediate attention.
    Critical,
}

/// `OpenAPI` mirror of [`multiview_core::alarm::AlarmKind`] (probe/fault taxonomy).
///
/// Serde-equivalent: a unit enum rendered as its `PascalCase` variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub enum AlarmKindDoc {
    /// Picture black below a luma threshold for the dwell window.
    Black,
    /// Picture frozen for the dwell window.
    Freeze,
    /// Audio silence below a level threshold for the dwell window.
    Silence,
    /// Audio over the permitted ceiling.
    OverLevel,
    /// Audio sample/true-peak clipping.
    Clip,
    /// A channel pair is phase-inverted.
    PhaseInvert,
    /// Integrated/short-term loudness violates the target profile.
    LoudnessViolation,
    /// Captions/subtitles expected but absent.
    CaptionLoss,
    /// Signalled format/standard no longer matches expectation.
    FormatMismatch,
    /// No usable signal on the input.
    SignalLoss,
    /// The external timing reference (PTP) the receiver disciplines to has
    /// been lost (AES67-9).
    ReferenceLoss,
}

/// `OpenAPI` mirror of [`multiview_core::alarm::AlarmScope`].
///
/// Serde-equivalent: internally tagged on `kind`, `snake_case` variant tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AlarmScopeDoc {
    /// A single named probe.
    Probe {
        /// Probe identifier.
        id: String,
    },
    /// A multiview tile, by zero-based index.
    Tile {
        /// Zero-based tile index.
        index: u32,
    },
    /// A named virtual/Boolean alarm group.
    Group {
        /// Group name.
        name: String,
    },
    /// The whole system.
    System,
}

/// `OpenAPI` mirror of [`multiview_core::alarm::AckState`].
///
/// Serde-equivalent: internally tagged on `state`, `PascalCase` variant tags; the
/// acknowledged variant carries `who` and `when` (nanoseconds).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state")]
#[non_exhaustive]
pub enum AckStateDoc {
    /// Not yet acknowledged by an operator.
    Unacked,
    /// Acknowledged: who acknowledged it and when (media-time nanoseconds).
    Acked {
        /// Operator/user identifier that acknowledged the alarm.
        who: String,
        /// When the acknowledgement happened, media-time nanoseconds.
        when: i64,
    },
}

/// `OpenAPI` mirror of [`multiview_core::alarm::AlarmRecord`].
///
/// Serde-equivalent field-for-field. `id` is the alarm id string;
/// `raised_at`/`dwell` are media-time nanoseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AlarmRecordDoc {
    /// Stable identity of this alarm instance.
    pub id: String,
    /// The probe/fault class that raised it.
    pub kind: AlarmKindDoc,
    /// Current perceived severity (X.733).
    pub severity: PerceivedSeverityDoc,
    /// What the alarm applies to.
    pub scope: AlarmScopeDoc,
    /// When the alarm was first raised, media-time nanoseconds.
    pub raised_at: i64,
    /// How long the condition has persisted, media-time nanoseconds.
    pub dwell: i64,
    /// Whether the alarm is latched.
    pub latched: bool,
    /// Operator acknowledgement state.
    pub ack: AckStateDoc,
}

// ---- Tally / salvo / IS-07 mirrors (Wave C operator surface) ----

/// `OpenAPI` mirror of [`multiview_core::tally::TallyColor`] (the TSL UMD palette).
///
/// Serde-equivalent: a unit enum rendered as its `PascalCase` variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub enum TallyColorDoc {
    /// Lamp off (TSL code 0).
    Off,
    /// Red — program / on-air (TSL code 1).
    Red,
    /// Green — preview (TSL code 2).
    Green,
    /// Amber — a third/ISO state (TSL code 3).
    Amber,
}

/// `OpenAPI` mirror of [`multiview_core::tally::BusSource`].
///
/// Serde-equivalent: internally tagged on `kind`, `snake_case` variant tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum BusSourceDoc {
    /// The program / on-air bus.
    Program,
    /// The preview / next bus.
    Preview,
    /// An auxiliary bus, by zero-based index.
    Aux {
        /// Zero-based aux bus index.
        index: u32,
    },
    /// An isolated (ISO) record bus, by zero-based index.
    Iso {
        /// Zero-based ISO bus index.
        index: u32,
    },
}

/// `OpenAPI` mirror of [`multiview_core::tally::TallyState`].
///
/// Serde-equivalent: `brightness` is the bare 2-bit level (`0..=3`) because the
/// core `Brightness` is a newtype that serialises as its inner number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TallyStateDoc {
    /// The lamp colour.
    pub color: TallyColorDoc,
    /// The lamp brightness level (`0..=3`).
    pub brightness: u8,
    /// Which bus this state came from.
    pub source: BusSourceDoc,
}

/// `OpenAPI` mirror of [`multiview_events::TallyTarget`].
///
/// Serde-equivalent: internally tagged on `kind`, `snake_case` variant tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TallyTargetDoc {
    /// A multiview tile, by zero-based index.
    Tile {
        /// Zero-based tile index.
        index: u32,
    },
    /// A named UMD/tally element.
    Element {
        /// Element name.
        name: String,
    },
}

/// `OpenAPI` mirror of [`crate::tally_state::TallyEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TallyEntryDoc {
    /// What the tally state applies to.
    pub target: TallyTargetDoc,
    /// The resolved tally lamp state.
    pub state: TallyStateDoc,
}

/// `OpenAPI` mirror of [`crate::routes::tally::OverrideRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OverrideRequestDoc {
    /// The tally target the override applies to.
    pub target: TallyTargetDoc,
    /// The lamp colour to force.
    pub color: TallyColorDoc,
}

/// `OpenAPI` mirror of [`crate::routes::tally::ClearOverrideRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ClearOverrideRequestDoc {
    /// The tally target whose override is cleared.
    pub target: TallyTargetDoc,
}

/// `OpenAPI` mirror of [`multiview_config::SourceRecall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SourceRecallDoc {
    /// The cell id whose source binding changes.
    pub cell: String,
    /// The managed source id to bind into the cell.
    pub input_id: String,
}

/// `OpenAPI` mirror of [`multiview_config::TallyRecall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TallyRecallDoc {
    /// The cell id whose tally is forced.
    pub cell: String,
    /// The lamp colour to assert.
    pub color: TallyColorDoc,
}

/// `OpenAPI` mirror of [`multiview_config::UmdRecall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UmdRecallDoc {
    /// The cell id whose UMD label changes.
    pub cell: String,
    /// The label text to display.
    pub text: String,
}

/// `OpenAPI` mirror of [`multiview_config::Salvo`].
///
/// Serde-equivalent field-for-field; the optional fields skip when empty/absent
/// exactly as the config type does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SalvoDoc {
    /// Stable salvo id (unique within the document).
    pub id: String,
    /// Human-friendly display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Recall a named layout (preset or head layout name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<String>,
    /// Source rebindings.
    #[serde(default)]
    pub sources: Vec<SourceRecallDoc>,
    /// Forced tally states.
    #[serde(default)]
    pub tally: Vec<TallyRecallDoc>,
    /// UMD label changes.
    #[serde(default)]
    pub umd: Vec<UmdRecallDoc>,
    /// Patch crosspoints taken atomically at one tick through the
    /// `POST /patch/take` set path (#308); the `/patch` crosspoint shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patch: Vec<crate::routes::patch::PatchCrosspoint>,
    /// The patch crosspoints' on-air guard (default `protect`).
    #[serde(default, skip_serializing_if = "is_protect")]
    pub on_air: crate::routes::patch::OnAir,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
// reason: serde's `skip_serializing_if` passes a reference.
fn is_protect(on_air: &crate::routes::patch::OnAir) -> bool {
    *on_air == crate::routes::patch::OnAir::Protect
}

/// `OpenAPI` mirror of [`multiview_config::BitColor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BitColorDoc {
    /// The zero-based bit position in the incoming tally word.
    pub bit: u8,
    /// The lamp colour asserted when the bit is set.
    pub color: TallyColorDoc,
}

/// `OpenAPI` mirror of [`multiview_config::IndexCell`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct IndexCellDoc {
    /// The zero-based source/display index in the tally protocol.
    pub index: u32,
    /// The cell id the index resolves to.
    pub cell: String,
}

/// `OpenAPI` mirror of [`multiview_config::TallyProfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TallyProfileDoc {
    /// Stable profile id (unique within the document).
    pub id: String,
    /// Bit→colour rules.
    #[serde(default)]
    pub bit_colors: Vec<BitColorDoc>,
    /// Protocol-index→cell address map.
    #[serde(default)]
    pub index_cells: Vec<IndexCellDoc>,
}

// ---- Stream-inventory mirrors (RT-3 read-only discovery; ADR-0034 §3/§9) ----
//
// `GET /api/v1/inputs/{id}/streams` returns the serde-serialised
// `multiview_core::stream::StreamInventory` verbatim. Like the alarm/tally
// surfaces above, that type lives in the frozen, web-free `multiview-core`
// crate (no `utoipa::ToSchema`), so these `*Doc` mirrors own the OpenAPI
// contract: their serde shapes match the core types field-for-field and
// tag-for-tag. A round-trip pin test (`tests/input_streams.rs`) keeps them from
// drifting. The handlers serialise the real core type; these are documentation
// only.

/// `OpenAPI` mirror of [`multiview_core::stream::StabilityTier`].
///
/// Serde-equivalent: a unit enum, `snake_case` (`hard` / `soft`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StabilityTierDoc {
    /// A genuinely-stable key (TS PID, HLS group+name): survives a re-probe.
    Hard,
    /// A heuristic key (ordinal-bearing hash): an operator-visible reorder risk.
    Soft,
}

/// `OpenAPI` mirror of [`multiview_config::YoutubeAddressFamily`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum YoutubeAddressFamilyDoc {
    /// System default first; a bot-checked resolve is repeated over IPv4.
    Auto,
    /// Always IPv4.
    V4,
    /// Always IPv6.
    V6,
}

/// `OpenAPI` mirror of [`multiview_core::stream::DataKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DataKindDoc {
    /// SCTE-35 ad/splice signalling.
    Scte35,
    /// SMPTE ST 0601 KLV metadata.
    Klv,
}

/// `OpenAPI` mirror of [`multiview_core::stream::TcSourceKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TcSourceKindDoc {
    /// Linear timecode.
    Ltc,
    /// Vertical-interval timecode.
    Vitc,
    /// Ancillary timecode (SMPTE RP 188).
    AtcRp188,
    /// Generated from the output clock (no embedded source timecode).
    Generated,
}

/// `OpenAPI` mirror of [`multiview_core::stream::StreamKind`].
///
/// Serde-equivalent: internally tagged on `kind` with the payload (for the
/// data/timecode variants) under `payload`, `snake_case` tags. This is the same
/// `kind`/`payload` pair the descriptor flattens in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StreamKindDoc {
    /// A video elementary stream.
    Video,
    /// An audio elementary stream.
    Audio,
    /// A subtitle / caption elementary stream.
    Subtitle,
    /// A data elementary stream (SCTE-35 / KLV) — passthrough, never decoded.
    Data(DataKindDoc),
    /// A timecode elementary stream — carried, not composited.
    Timecode(TcSourceKindDoc),
}

/// `OpenAPI` mirror of [`multiview_core::stream::StreamDetail`].
///
/// Serde-equivalent: adjacently tagged (`detail` / `params`), `snake_case` tags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "detail", content = "params", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StreamDetailDoc {
    /// Video-stream geometry + cadence.
    Video {
        /// Coded width in pixels (`0` if undeclared).
        width: u32,
        /// Coded height in pixels (`0` if undeclared).
        height: u32,
        /// The container's declared average frame rate, if any (exact rational
        /// `[num, den]` — never a float fps, invariant #3).
        frame_rate: Option<[i64; 2]>,
    },
    /// Audio-track layout.
    Audio {
        /// Channel count (`0` if undeclared).
        channels: u16,
        /// Sample rate in Hz (`0` if undeclared).
        sample_rate: u32,
    },
    /// Subtitle / caption track flags.
    Subtitle {
        /// Whether the track is flagged "forced".
        forced: bool,
    },
    /// A passthrough (SCTE-35 / KLV data or timecode) stream — no AV detail.
    Passthrough,
}

/// `OpenAPI` mirror of [`multiview_core::stream::StableStreamId`].
///
/// Serde-equivalent field-for-field: a kind-scope discriminant char, the opaque
/// stable key string, and the stability tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StableStreamIdDoc {
    /// The kind-scope discriminant character (`v`/`a`/`s`/`d`/`t`).
    pub kind_scope: char,
    /// The opaque, stable key string (kind-scope excluded).
    pub key: String,
    /// How stable the key is.
    pub tier: StabilityTierDoc,
}

/// `OpenAPI` mirror of [`multiview_core::stream::StreamDescriptor`].
///
/// Serde-equivalent: the [`StreamKindDoc`] is **flattened** (so a descriptor
/// carries a single `kind` / `payload` pair at its top level) alongside the
/// adjacently-tagged [`StreamDetailDoc`]. `language` is a BCP-47 string or
/// `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StreamDescriptorDoc {
    /// The stable, kind-scoped identity a crosspoint binds to.
    pub id: StableStreamIdDoc,
    /// The canonical media kind (flattened `kind` / `payload`).
    #[serde(flatten)]
    pub kind: StreamKindDoc,
    /// The validated BCP-47 language tag, if the container declared a usable one.
    pub language: Option<String>,
    /// The codec descriptor name (e.g. `h264`, `aac`, `dvbsub`).
    pub codec: String,
    /// The track title / handler name, if declared.
    pub title: Option<String>,
    /// Whether the container flags this stream as default for its kind.
    pub default: bool,
    /// The kind-specific detail.
    pub detail: StreamDetailDoc,
}

/// `OpenAPI` mirror of [`multiview_core::stream::StreamInventory`].
///
/// The full, typed list of every elementary stream an input offers (RT-3). This
/// is the body of `GET /api/v1/inputs/{id}/streams`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StreamInventoryDoc {
    /// The owning input's id, if known.
    pub input_id: Option<String>,
    /// Every elementary stream the input offers, in container order.
    pub streams: Vec<StreamDescriptorDoc>,
}

/// `OpenAPI` mirror of [`multiview_config::routing::StreamSelector`] (RT-4).
///
/// Serde-equivalent: internally tagged on `by`, `snake_case` tags — never
/// `untagged` (ADR-0010). Picks **which** elementary stream of a kind a
/// [`StreamRefDoc`] addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "by", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StreamSelectorDoc {
    /// Select the stream at this 0-based index within its kind.
    Index {
        /// The 0-based index among same-kind streams.
        index: usize,
    },
    /// Select the first stream whose BCP-47 / ISO-639 language tag matches.
    Language {
        /// The requested BCP-47 / ISO-639 language tag.
        language: String,
    },
    /// Let the input pick its best stream of the kind (the default).
    Best,
    /// Select by a stable, kind-scoped id (`StableStreamId`).
    StreamId {
        /// The stable stream id string (e.g. `v/pid:256`).
        id: String,
    },
}

/// `OpenAPI` mirror of [`multiview_config::routing::StreamRef`] (RT-4 / RT-11).
///
/// A reference to **one elementary stream of one input** — the source side of a
/// crosspoint take. Serde-equivalent: `kind` is a **nested** adjacently-tagged
/// [`StreamKindDoc`] object (`kind = { kind = "video" }`), not flattened — exactly
/// as `StreamRef` serialises (a pinned round-trip test guards against drift).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StreamRefDoc {
    /// The managed input id this stream comes from.
    pub input_id: String,
    /// The canonical kind of the elementary stream (nested `kind`/`payload`).
    pub kind: StreamKindDoc,
    /// Which stream of that kind to use (absent ⇒ `best`).
    #[serde(default = "default_best_selector")]
    pub selector: StreamSelectorDoc,
}

/// The default selector for [`StreamRefDoc`] (`best`), mirroring the config
/// default.
fn default_best_selector() -> StreamSelectorDoc {
    StreamSelectorDoc::Best
}

/// `OpenAPI` mirror of [`multiview_control::routing::RouteTarget`] (RT-11).
///
/// The destination a crosspoint take re-points — internally tagged on `kind`,
/// `snake_case`, never `untagged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RouteTargetDoc {
    /// A layout video cell.
    VideoCell {
        /// The destination cell id.
        cell: String,
    },
    /// The mixed program-bus channel (absorbs the source layout).
    AudioProgramBus {
        /// The program-bus channel name.
        channel: String,
    },
    /// A named discrete output track (its layout is pinned for the session).
    AudioDiscreteTrack {
        /// The discrete-track name.
        track: String,
        /// The pinned channel count, if known (the classifier's compare target).
        #[serde(default)]
        pinned_channels: Option<u16>,
    },
    /// A subtitle / caption layer.
    SubtitleLayer {
        /// The destination layer id.
        layer: String,
    },
}

/// `OpenAPI` mirror of [`multiview_events::WarningSeverity`] (SA-0).
///
/// Serde-equivalent: a unit enum rendered as its `snake_case` variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WarningSeverityDoc {
    /// Informational.
    Info,
    /// Degraded but operating.
    Warning,
    /// Operator action required.
    Critical,
}

/// `OpenAPI` mirror of [`multiview_events::WarningCode`] (SA-0 catalog).
///
/// Serde-equivalent: a unit enum rendered as its `kebab-case` variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum WarningCodeDoc {
    /// A GPU is present but the compositor resolved a software/CPU adapter.
    GpuPresentNoVulkanAdapter,
    /// Multicast is configured inside a container without host networking.
    ContainerNoHostNetworking,
    /// Sources linked to an IPTV-ORG catalogue entry need attention.
    CatalogueLinkAttention,
    /// The saved accepted state could not start; the engine started from the
    /// last state that started (#317).
    AcceptedStateRejected,
    /// The front-door TLS certificate is failing to renew or has expired.
    TlsCertificate,
    /// A boot-file edit removed items the accepted state had (#367).
    ConfigFileRemovedAccepted,
    /// A wanted source has failed to produce media; one entry per authorized source.
    SourceFailed,
    /// A wanted source cannot show the captions it is set to; one entry per authorized source.
    CaptionsUnavailable,
    /// An ISO recorder stopped for lack of disk space.
    IsoDiskPressure,
    /// A program recorder stopped for lack of disk space.
    ProgramDiskPressure,
    /// A recorder paused after a write failure.
    RecordingWriteFailing,
    /// An operator must re-arm a recorder after a fault.
    RecordingDisarmed,
    /// A recorder queue overflowed and dropped data.
    RecordingDropping,
}

/// `OpenAPI` mirror of [`multiview_events::HealthWarning`] (SA-0).
///
/// The body of `GET /api/v1/health`: an actionable health warning carrying a
/// stable `code` + a `remediation`. A round-trip test (`tests/health.rs`) pins
/// this shape to the real `multiview_events::HealthWarning` so they cannot drift.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct HealthWarningDoc {
    /// The stable catalog code — the dedupe key the store + UI coalesce on.
    pub code: WarningCodeDoc,
    /// The severity.
    pub severity: WarningSeverityDoc,
    /// The affected subsystem (e.g. `compositor`, `decode`, `encode`, `gpu`).
    pub subsystem: String,
    /// A clear, human-readable description of the condition.
    pub message: String,
    /// The concrete remediation — what the operator must do to fix it.
    pub remediation: String,
    /// When the condition was first raised (engine monotonic nanoseconds).
    pub since: i64,
    /// Whether the condition is currently active.
    pub active: bool,
}

// ---------------------------------------------------------------------------
// Resource-body mirrors (ADR-W015): the `OpenAPI` contract for the documents
// accepted by `/api/v1/sources|outputs|overlays`. The handlers validate and
// store the real `multiview_config` types; these mirrors exist only so the
// generated document (and the generated SPA client) describes the per-kind
// fields instead of an opaque object. `tests/typed_resources.rs` pins the
// shapes together so they cannot drift.
// ---------------------------------------------------------------------------

/// `OpenAPI` mirror of `multiview_config::SourceAuth` (reference-only secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct SourceAuthDoc {
    /// A secret reference (e.g. `op://Servers/cam/credentials`), never plaintext.
    pub secret_ref: String,
}

/// `OpenAPI` mirror of `multiview_config::ColorOverride` (four color axes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct ColorOverrideDoc {
    /// Primaries axis (`auto` or an explicit primaries token).
    #[serde(default)]
    pub primaries: Option<String>,
    /// Transfer axis.
    #[serde(default)]
    pub transfer: Option<String>,
    /// Matrix axis.
    #[serde(default)]
    pub matrix: Option<String>,
    /// Range axis.
    #[serde(default)]
    pub range: Option<String>,
}

/// `OpenAPI` mirror of `multiview_config::CaptionSelector` (tagged by `mode`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CaptionSelectorDoc {
    /// Auto-select the first usable caption track.
    Auto,
    /// Captions explicitly disabled.
    Off,
    /// DVB teletext, addressed by page.
    TeletextPage {
        /// Teletext page number (typically `100`–`899`).
        page: u16,
    },
    /// A subtitle track by stream id or language tag.
    Track {
        /// The track identifier.
        id: String,
    },
    /// Embedded CEA-608/708 captions by field/service.
    EmbeddedCc {
        /// The caption field/service selector (e.g. `cc1`).
        field: String,
    },
    /// An external sidecar subtitle file (SRT/WebVTT).
    Sidecar {
        /// Filesystem path to the sidecar.
        path: String,
    },
}

/// `OpenAPI` mirror of `multiview_config::placement::PinVendor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PinVendorDoc {
    /// NVIDIA.
    Nvidia,
    /// Intel.
    Intel,
    /// AMD.
    Amd,
    /// Apple.
    Apple,
}

/// `OpenAPI` mirror of `multiview_config::placement::DevicePin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct DevicePinDoc {
    /// The vendor family.
    pub vendor: PinVendorDoc,
    /// The vendor's stable device handle (UUID / PCI bus id / registryID).
    pub stable_id: String,
}

/// `OpenAPI` mirror of `multiview_config::RistProfile` (VSF `TR-06`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RistProfileDoc {
    /// Simple Profile (`TR-06-1`).
    Simple,
    /// Main Profile (`TR-06-2`) — the default.
    #[default]
    Main,
    /// Advanced Profile (`TR-06-3`) — Tier-1/2 only.
    Advanced,
}

/// `OpenAPI` mirror of `multiview_config::RistAesBits` (RIST PSK key length).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RistAesBitsDoc {
    /// `AES-128`.
    Aes128,
    /// `AES-256`.
    Aes256,
}

/// `OpenAPI` mirror of `multiview_config::RistEncryption` (PSK; secret by
/// reference only — never a plaintext key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct RistEncryptionDoc {
    /// `AES` key length (`aes128` / `aes256`).
    pub aes_bits: RistAesBitsDoc,
    /// Reference to the pre-shared passphrase (`op://…` / `env:VAR`); resolved
    /// at run time, never stored or logged in plaintext.
    pub secret_ref: String,
}

/// `OpenAPI` mirror of `multiview_config::RistPeer` (Tier-2 bonding endpoint).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct RistPeerDoc {
    /// The peer's `rist://host:port` URL.
    pub url: String,
}

/// `OpenAPI` mirror of `multiview_config::RistOptions` (typed RIST connection
/// options; lowered to the `rist://…?…` `AVIO` URL on the Tier-0 `FFmpeg` path).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct RistOptionsDoc {
    /// RIST profile (absent ⇒ `main`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<RistProfileDoc>,
    /// Recovery/jitter buffer depth in milliseconds (the `ARQ` window;
    /// `0`/absent ⇒ `librist` auto).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffer_ms: Option<u32>,
    /// `MPEG-TS`-aligned packet size (default 1316).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pkt_size: Option<u16>,
    /// Pre-shared-key `AES` encryption (Main Profile).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<RistEncryptionDoc>,
    /// Tier-2 only: bonding/load-sharing peers (rejected on the Tier-0 build).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bonding: Vec<RistPeerDoc>,
}

/// `OpenAPI` mirror of `multiview_config::ClockFaceConfig`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ClockFaceDoc {
    /// Analog face.
    #[default]
    Analog,
    /// Digital readout.
    Digital,
    /// Dual: an analogue face with a digital readout beneath it.
    Dual,
}

/// Default `true` (serde `default` for the timer overrun-badge opt-out boolean,
/// mirroring the config schema's `default_true`).
const fn default_true() -> bool {
    true
}

/// `OpenAPI` mirror of `multiview_config::timer::TimerDirection`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TimerDirectionDoc {
    /// Count down to the target. The default.
    #[default]
    Down,
    /// Count up from the target.
    Up,
}

/// `OpenAPI` mirror of `multiview_config::timer::TimerOnTarget`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TimerOnTargetDoc {
    /// Freeze at `00:00:00`. The default.
    #[default]
    Hold,
    /// Roll past the target in the same direction.
    Continue,
    /// Count down to zero, then count the overrun up.
    ZeroThenUp,
    /// Re-arm to the next occurrence (time-of-day + `recur_daily` only).
    Recur,
}

/// `OpenAPI` mirror of `multiview_config::timer::TimerFormat`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TimerFormatDoc {
    /// `D:HH:MM:SS`, day field dropped when zero. The default.
    #[default]
    DHhMmSs,
    /// `HH:MM:SS`.
    HhMmSs,
    /// `MM:SS`.
    MmSs,
    /// `HH:MM:SS:FF` (frames from the canvas cadence).
    HhMmSsFf,
    /// Drop leading zero units (`5:00`, `1:05:00`, `2d 01:05:00`).
    Auto,
}

/// `OpenAPI` mirror of `multiview_config::timer::TimerTarget` (tagged by
/// `target`; flattened into the `Timer` source variant alongside `kind`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "target", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TimerTargetDoc {
    /// A wall-clock time-of-day in a zone; the next (down) or most-recent (up)
    /// occurrence. `recur_daily` re-arms each day.
    TimeOfDay {
        /// The wall-clock time `"HH:MM:SS"` (24-hour).
        at: String,
        /// IANA timezone id; preferred over `tz_offset_minutes`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        /// Fixed UTC offset in minutes (legacy / no-DST). Ignored when set.
        #[serde(default)]
        tz_offset_minutes: i32,
        /// Re-arm to the next day's occurrence each day.
        #[serde(default)]
        recur_daily: bool,
    },
    /// An absolute date+time `"YYYY-MM-DDTHH:MM:SS"` resolved in the zone.
    DateTime {
        /// Local wall-clock date+time (RFC3339 without a trailing zone).
        at: String,
        /// IANA timezone id; preferred over `tz_offset_minutes`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        /// Fixed UTC offset in minutes (legacy / no-DST). Ignored when set.
        #[serde(default)]
        tz_offset_minutes: i32,
    },
}

/// `OpenAPI` mirror of `multiview_config::WeatherTemplate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WeatherTemplateDoc {
    /// Seven daily columns.
    #[default]
    SevenDay,
    /// Today's detail + latest observation.
    Today,
}

/// `OpenAPI` mirror of `multiview_config::WeatherBackground`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WeatherBackgroundDoc {
    /// Opaque dark gradient.
    #[default]
    Gradient,
    /// Transparent background, translucent panels (NV12 + alpha).
    Transparent,
}

/// `OpenAPI` mirror of `multiview_config::GraphicsBus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GraphicsBusDoc {
    /// What is on air (transparent when clear).
    #[default]
    Program,
    /// What is cued.
    Preview,
}

/// `OpenAPI` mirror of `multiview_config::SourceKind` (tagged by `kind`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SourceKindDoc {
    /// Built-in colour bars (`test` is a back-compat alias).
    #[serde(alias = "test")]
    Bars,
    /// A solid-colour slate.
    Solid {
        /// Fill colour as `#RRGGBB`/`#RGB` hex.
        color: String,
    },
    /// A full-frame clock.
    Clock {
        /// Analog (default), digital, or dual face.
        #[serde(default)]
        face: ClockFaceDoc,
        /// 12-hour vs 24-hour mode (default 24-hour).
        #[serde(default)]
        twelve_hour: bool,
        /// IANA timezone id (e.g. `Australia/Sydney`), preferred over
        /// `tz_offset_minutes` and DST-resolved per displayed instant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        /// Fixed timezone offset from UTC in minutes (`-720..=840`); ignored when
        /// `timezone` is set.
        #[serde(default)]
        tz_offset_minutes: i32,
        /// Operator location/label drawn on the face.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Draw a `UTC±HH:MM` offset badge for the displayed instant.
        #[serde(default)]
        show_offset: bool,
        /// Draw the disciplined-reference (PTP/NTP/SYS) badge. Display only.
        #[serde(default)]
        show_reference: bool,
        /// Draw hour numerals on the analogue / dual face.
        #[serde(default)]
        numerals: bool,
    },
    /// A digital countdown / count-up to a target (ADR-0047).
    Timer {
        /// The target instant (tagged on `target`, flattened to the top level).
        #[serde(flatten)]
        target: TimerTargetDoc,
        /// Count `down` (default) to the target or `up` from it.
        #[serde(default)]
        direction: TimerDirectionDoc,
        /// At/after-target behaviour (default `hold`).
        #[serde(default)]
        on_target: TimerOnTargetDoc,
        /// Display format (default `d_hh_mm_ss`).
        #[serde(default)]
        format: TimerFormatDoc,
        /// Operator label drawn with the count.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// Overrun prefix override (default `+` past the target).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overrun_prefix: Option<String>,
        /// Draw the overrun a11y badge (`OVER` / `ELAPSED`) past the target.
        #[serde(default = "default_true")]
        overrun_badge: bool,
    },
    /// A BOM weather graphic for one `[weather]` location.
    Weather {
        /// The weather location id.
        location: String,
        /// `seven_day` (default) or `today`.
        #[serde(default)]
        template: WeatherTemplateDoc,
        /// `gradient` (default, opaque) or `transparent` (alpha panels).
        #[serde(default)]
        background: WeatherBackgroundDoc,
    },
    /// One prepared graphics item rendered full-time.
    Graphic {
        /// The `[[graphics.items]]` id.
        item: String,
    },
    /// A graphics playout channel output (program or preview bus).
    GraphicsChannel {
        /// The `[[graphics.channels]]` id.
        channel: String,
        /// `program` (default) or `preview`.
        #[serde(default)]
        bus: GraphicsBusDoc,
    },
    /// RTSP pull.
    Rtsp {
        /// Source URL.
        url: String,
    },
    /// HLS / M3U pull.
    Hls {
        /// Playlist URL.
        url: String,
        /// Optional `User-Agent` header (printable, no CR/LF, <= 1 KiB).
        #[serde(default)]
        user_agent: Option<String>,
        /// Optional `Referer` header (printable, no CR/LF, <= 1 KiB).
        #[serde(default)]
        referrer: Option<String>,
    },
    /// `YouTube` live, resolved to HLS at runtime.
    Youtube {
        /// Watch/live/channel URL.
        url: String,
        /// Address family of the `yt-dlp` resolve (issue #498). Absent ⇒
        /// `[system.youtube] address_family`, else `auto`.
        #[serde(default)]
        address_family: Option<YoutubeAddressFamilyDoc>,
    },
    /// MPEG-TS input.
    Ts {
        /// Source URL.
        url: String,
    },
    /// SRT input.
    Srt {
        /// Source URL.
        url: String,
    },
    /// RIST (VSF `TR-06`) input — the open-standard sibling of SRT (ADR-0095).
    Rist {
        /// Source URL (`rist://[::]:port` or peer host).
        url: String,
        /// Optional typed RIST options (profile, buffer, PSK encryption, …).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rist: Option<RistOptionsDoc>,
    },
    /// RTMP input.
    Rtmp {
        /// Source URL.
        url: String,
    },
    /// WHIP ingest (RFC 9725) contribution source; the endpoint is
    /// `POST /api/v1/whip/{id}`, derived from the source id.
    Webrtc {
        /// Optional per-source publisher bearer token (write-only secret).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        /// Accept the publisher's Opus audio (default `true`).
        #[serde(default = "default_true")]
        audio: bool,
    },
    /// Media-over-QUIC ingest contribution source. A publisher leases a
    /// single-use ticket URL from `POST /api/v1/sources/{id}/moq-publish`
    /// (Bearer credential) and publishes the broadcast named the source id.
    Moq {
        /// Optional per-source publisher bearer token (write-only secret).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        /// Ingest the publisher's audio rendition (default `true`).
        #[serde(default = "default_true")]
        audio: bool,
    },
    /// NDI input, bound by source name.
    Ndi {
        /// NDI source name.
        name: String,
    },
    /// File input.
    File {
        /// Filesystem path.
        path: String,
    },
    /// AES67 / ST 2110-30 audio-over-IP receive (SDP-bound).
    Aes67 {
        /// Static SDP session description (RFC 4566/8866), as text or a URL.
        sdp: String,
        /// Optional SAP session id or NMOS sender id for dynamic discovery.
        #[serde(default)]
        session_id: Option<String>,
        /// Optional multicast `group:port` override (`[ff3e::1]:5004`).
        #[serde(default)]
        multicast: Option<String>,
        /// Optional receive jitter-buffer lead in milliseconds (link offset).
        #[serde(default)]
        link_offset_ms: Option<u32>,
        /// Optional PTP domain (`0` ST 2110-30-strict, `1..=127` otherwise).
        #[serde(default)]
        ptp_domain: Option<u8>,
    },
}

/// `OpenAPI` mirror of `multiview_config::WallClockUse` (ADR-0038 verb).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WallClockUseDoc {
    /// Use the detected wall-clock (rebase when Trusted). The default.
    #[default]
    Use,
    /// Discard it (reclock-to-house).
    Discard,
}

/// `OpenAPI` mirror of `multiview_config::SourceWallClock` (ADR-0038 verb).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct SourceWallClockDoc {
    /// `use` (rebase when Trusted) or `discard` (reclock-to-house).
    #[serde(rename = "use", default)]
    pub use_: WallClockUseDoc,
}

/// `OpenAPI` mirror of `multiview_config::EpgMode` (epg-playlist).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EpgModeDoc {
    /// Resolve the guide automatically. The default.
    #[default]
    Automatic,
    /// Use the explicitly authored `url` and `channel_id`.
    Manual,
    /// Do not fetch a guide for this source (retains any configured url/id).
    Disabled,
}

/// `OpenAPI` mirror of `multiview_config::EpgSource` (epg-playlist):
/// a source's optional per-source EPG (XMLTV) acquisition block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct EpgSourceDoc {
    /// How the guide is obtained. Defaults to `automatic`.
    #[serde(default)]
    pub mode: EpgModeDoc,
    /// Optional HTTP(S) XMLTV feed URL (credential-free).
    #[serde(default)]
    pub url: Option<String>,
    /// Optional exact provider channel id (as it appears in the XMLTV feed).
    #[serde(default)]
    pub channel_id: Option<String>,
    /// Optional secret-manager reference for the feed's credentials.
    #[serde(default)]
    pub secret_ref: Option<String>,
    /// Whether the feed may resolve to a private/link-local network address.
    #[serde(default)]
    pub allow_private_network: bool,
}

/// `OpenAPI` mirror of `multiview_config::PlaylistMetadata` (epg-playlist):
/// optional IPTV playlist presentation metadata for a source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct PlaylistMetadataDoc {
    /// Optional `tvg-id`: the EPG channel id this entry presents.
    #[serde(default)]
    pub tvg_id: Option<String>,
    /// Optional `tvg-name`: the channel name an IPTV playlist displays.
    #[serde(default)]
    pub name: Option<String>,
    /// Optional `tvg-logo`: a credential-free HTTP(S) URL to a logo image.
    #[serde(default)]
    pub logo: Option<String>,
    /// Optional `group-title`: the playlist section this entry appears under.
    #[serde(default)]
    pub group: Option<String>,
}

/// `OpenAPI` mirror of `multiview_config::IptvEntryKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum IptvEntryKindDoc {
    /// A configured HLS/LL-HLS output, published at its `/hls/…` URL.
    Output,
    /// A source published via an explicit upstream or local HLS grant.
    Source,
}

/// `OpenAPI` mirror of `multiview_config::IptvEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct IptvEntryDoc {
    /// Whether `ref` names an output or a source.
    pub kind: IptvEntryKindDoc,
    /// The referenced output id or source id.
    #[serde(rename = "ref")]
    pub reference: String,
    /// Published `tvg-id` override (also the guide channel id).
    #[serde(default)]
    pub tvg_id: Option<String>,
    /// Display-name override.
    #[serde(default)]
    pub name: Option<String>,
    /// `tvg-logo` override (credential-free http(s) URL).
    #[serde(default)]
    pub logo: Option<String>,
    /// `group-title` override.
    #[serde(default)]
    pub group: Option<String>,
    /// Explicit permission to publish the upstream URL (userinfo removed).
    #[serde(default)]
    pub allow_direct_source_url: bool,
    /// Serve a locally encoded HLS playlist instead of exposing the upstream URL.
    /// A source must grant exactly one delivery mode. Requires a URL-safe source id.
    #[serde(default)]
    pub allow_on_demand_hls: bool,
}

/// `OpenAPI` mirror of `multiview_config::IptvConfig` (`[iptv]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct IptvConfigDoc {
    /// Whether `/iptv/playlist.m3u8` and `/iptv/guide.xml` are served (default false).
    #[serde(default)]
    pub enabled: bool,
    /// Optional absolute public base URL for playlist links (default: request Host).
    #[serde(default)]
    pub public_base_url: Option<String>,
    /// Published entries in playlist order.
    #[serde(default)]
    pub entries: Vec<IptvEntryDoc>,
    /// Minutes between background guide refreshes while publication is
    /// enabled (default 30, 5..=1440).
    #[serde(default)]
    pub guide_refresh_minutes: Option<u32>,
}

/// `OpenAPI` mirror of `multiview_config::Source` — the body accepted by
/// `POST`/`PUT /api/v1/sources/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct SourceBodyDoc {
    /// Stable input id; may be omitted (the path id is injected).
    #[serde(default)]
    pub id: Option<String>,
    /// Human-friendly display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// The kind-specific payload (`kind` + its fields sit at top level).
    #[serde(flatten)]
    pub kind: SourceKindDoc,
    /// Reference-only credentials.
    #[serde(default)]
    pub auth: Option<SourceAuthDoc>,
    /// Per-source color override.
    #[serde(default)]
    pub color_override: Option<ColorOverrideDoc>,
    /// Caption/subtitle selector.
    #[serde(default)]
    pub captions: Option<CaptionSelectorDoc>,
    /// Operator decode-stage GPU pin.
    #[serde(default)]
    pub gpu_pin: Option<DevicePinDoc>,
    /// Wall-clock Use/Discard verb.
    #[serde(default)]
    pub wallclock: Option<SourceWallClockDoc>,
    /// Optional per-source EPG (XMLTV) acquisition block (epg-playlist).
    #[serde(default)]
    pub epg: Option<EpgSourceDoc>,
    /// Optional IPTV playlist presentation metadata (epg-playlist).
    #[serde(default)]
    pub playlist_metadata: Option<PlaylistMetadataDoc>,
    /// When the source starts: `always_on` (default; started at boot) or
    /// `on_demand` (idle until something consumes it).
    #[serde(default)]
    pub activation: Option<crate::source_demand::SourceActivationView>,
    /// Catalogue provenance (IPTV-ORG link).
    #[serde(default)]
    pub origin: Option<SourceOriginDoc>,
}

/// `OpenAPI` mirror of `multiview_config::OriginFollow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OriginFollowDoc {
    /// Never act on upstream changes.
    Manual,
    /// Notify the operator (default).
    #[default]
    Notify,
    /// Auto-apply same-channel URL/header updates.
    Auto,
}

/// `OpenAPI` mirror of `multiview_config::SourceOrigin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct SourceOriginDoc {
    /// Catalogue provider id (e.g. `iptv-org`).
    pub provider: String,
    /// Channel id; absent for no-metadata streams.
    #[serde(default)]
    pub channel: Option<String>,
    /// Feed id.
    #[serde(default)]
    pub feed: Option<String>,
    /// Stream URL as linked.
    #[serde(default)]
    pub stream_url: Option<String>,
    /// Catalogue labels at link time.
    #[serde(default)]
    pub labels: Vec<String>,
    /// RFC 3339 link timestamp.
    #[serde(default)]
    pub linked_at: Option<String>,
    /// Follow mode.
    #[serde(default)]
    pub follow: OriginFollowDoc,
}

/// `OpenAPI` mirror of `multiview_config::audio::OutputAudioMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OutputAudioModeDoc {
    /// Carry the mixed program bus plus every declared discrete track.
    Auto,
    /// Carry only the mixed program bus.
    Program,
    /// Carry an explicit list of selectable tracks.
    Tracks,
}

/// `OpenAPI` mirror of `multiview_config::audio::OutputAudio`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct OutputAudioDoc {
    /// `auto` (program + every declared track), `program` (mixed bus) or
    /// `tracks` (explicit selection).
    pub mode: OutputAudioModeDoc,
    /// The selectable-track list (used only in `tracks` mode).
    #[serde(default)]
    pub tracks: Vec<String>,
    /// Mix-minus return: declared source ids this output's program leaves out
    /// (at most 8 distinct sets per document; needs the program bus; not with
    /// `slots.audio`). Omitted or empty = the ordinary program.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

/// `OpenAPI` mirror of `multiview_config::OutputTimedMetadata` (ADR-0088 §4):
/// the HLS/TS now-playing/cue timed-metadata carrier opt-ins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct OutputTimedMetadataDoc {
    /// Emit in-band ID3 metadata frames as MPEG-TS PES.
    #[serde(default)]
    pub id3: bool,
    /// Emit out-of-band `EXT-X-DATERANGE` playlist tags.
    #[serde(default)]
    pub daterange: bool,
}

/// `OpenAPI` mirror of `multiview_config::OutputMetadata` (ADR-0088): per-output
/// declarative metadata intent, projected onto whatever the transport can carry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct OutputMetadataDoc {
    /// Service/program title (TS SDT `service_name`, RTMP `onMetaData` title,
    /// container `title`, SDP `s=`).
    #[serde(default)]
    pub title: Option<String>,
    /// Service provider (TS SDT `provider_name`). No carrier on most transports.
    #[serde(default)]
    pub provider: Option<String>,
    /// Primary program language, ISO-639-2 (three lowercase ASCII letters).
    #[serde(default)]
    pub language: Option<String>,
    /// DVB / MPEG-TS service id (program number), `1..=65535`.
    #[serde(default)]
    pub service_id: Option<u32>,
    /// Free-text description / comment (container `comment`, SDT free-text).
    #[serde(default)]
    pub description: Option<String>,
    /// Timed-metadata opt-ins (HLS/TS now-playing/cue side stream).
    #[serde(default)]
    pub timed: Option<OutputTimedMetadataDoc>,
}

/// `OpenAPI` mirror of `multiview_config::OrientationMode` (ADR-0089 §2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
#[non_exhaustive]
pub enum OrientationModeDoc {
    /// Prefer the display-rotation tag where the transport carries one, else
    /// rotate the pixels. The default.
    #[default]
    Auto,
    /// Emit the display-rotation tag only (rejected on tag-less transports).
    Tag,
    /// Produce a rotated-canvas rendition (real pixels).
    Pixels,
}

/// `OpenAPI` mirror of `multiview_config::OutputFlip` (ADR-0089 §2.2). A flip is
/// pixel-only (no container "flip" tag), so it forces the pixels path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
#[non_exhaustive]
pub enum OutputFlipDoc {
    /// No flip.
    #[default]
    None,
    /// Mirror horizontally.
    Horizontal,
    /// Mirror vertically.
    Vertical,
}

/// `OpenAPI` mirror of `multiview_core::layout::QuarterTurn` for the output
/// orientation turn (`none`/`cw90`/`cw180`/`cw270`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
#[non_exhaustive]
pub enum QuarterTurnDoc {
    /// No rotation (0°).
    #[default]
    None,
    /// 90° clockwise.
    Cw90,
    /// 180°.
    Cw180,
    /// 270° clockwise.
    Cw270,
}

/// `OpenAPI` mirror of `multiview_config::OutputOrientation` (ADR-0089):
/// per-output presentation orientation (quarter-turn + mechanism + flip).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct OutputOrientationDoc {
    /// The clockwise quarter-turn. Defaults to `none`.
    #[serde(default)]
    pub turn: QuarterTurnDoc,
    /// The orientation mechanism. Defaults to `auto`.
    #[serde(default)]
    pub mode: OrientationModeDoc,
    /// Optional flip (forces the pixels path). Defaults to `none`.
    #[serde(default)]
    pub flip: OutputFlipDoc,
}

/// `OpenAPI` mirror of `multiview_config::audio::AudioChannels` (tagged by
/// `kind`, `snake_case`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum AudioChannelsDoc {
    /// Single channel.
    Mono,
    /// Two channels: L, R.
    Stereo,
    /// Six channels: L, R, C, LFE, Ls, Rs (the BS.1770 5.1 ordering).
    FivePointOne,
}

/// `OpenAPI` mirror of `multiview_config::audio::AudioRoute` — one per-input
/// route in the audio-routing document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AudioRouteDoc {
    /// The managed source id (`sources[].id`) this route takes audio from.
    pub input_id: String,
    /// The channel layout requested for this input.
    pub channels: AudioChannelsDoc,
    /// The named discrete output track (absent ⇒ program bus only). `"prog"`
    /// is reserved for the mixed program bus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_track: Option<String>,
    /// ISO-639 language tag advertised for the discrete track (e.g. `"eng"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Human-friendly track title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Whether this input contributes to the mixed program bus.
    #[serde(default)]
    pub include_in_program_bus: bool,
    /// Program-bus contribution gain in dB (`0.0` ⇒ unity; must be finite).
    #[serde(default)]
    pub gain_db: f32,
    /// Whether this input is muted on the program bus (its discrete track, if
    /// any, stays declared).
    #[serde(default)]
    pub mute: bool,
}

/// `OpenAPI` mirror of `multiview_config::AudioRouting` — the body accepted by
/// `PUT /api/v1/audio-routing` (the whole-document `[audio]` block).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AudioRoutingDoc {
    /// The working/program-bus sample rate in Hz (exact integer, > 0).
    pub sample_rate_hz: u32,
    /// The per-input routes.
    #[serde(default)]
    pub routes: Vec<AudioRouteDoc>,
}

/// One discrete-track rename a routing `PUT`'s propagation applied to an
/// output (ADR-R005 §4.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct RenamedTrackDoc {
    /// The track name the output's selection carried before the replace.
    pub from: String,
    /// The name it now carries.
    pub to: String,
}

/// One output a routing `PUT`'s rename/removal propagation rewrote
/// (ADR-R005 §4.3): a renamed or removed discrete `target_track` the output's
/// `mode = "tracks"` selection carried is rewritten in the SAME atomic commit
/// as the routing replace — never left dangling, never requiring a
/// hand-staged intermediate PUT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct OutputsUpdatedEntryDoc {
    /// The output's stable REST id (`/api/v1/outputs/{id}`).
    pub output: String,
    /// Track names dropped from this output's selection.
    pub removed: Vec<String>,
    /// Discrete tracks this output's selection now follows under a new name.
    pub renamed: Vec<RenamedTrackDoc>,
}

/// The response envelope of `GET`/`PUT /api/v1/audio-routing`.
///
/// The GET is **404-free**: an unconfigured deployment answers
/// `configured: false` with a `null` document and `selectable_tracks` of just
/// the always-available program bus `"prog"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct AudioRoutingStateDoc {
    /// Whether an audio-routing document is configured.
    pub configured: bool,
    /// The routing document, or `null` when unconfigured.
    pub routing: Option<AudioRoutingDoc>,
    /// `"prog"` + every declared discrete track, in declaration order — the
    /// set per-output `audio.tracks` selections resolve against.
    pub selectable_tracks: Vec<String>,
    /// Outputs a successful `PUT`'s rename/removal propagation rewrote
    /// (ADR-R005 §4.3), in output order. Always empty on `GET`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs_updated: Vec<OutputsUpdatedEntryDoc>,
}

/// `OpenAPI` mirror of `multiview_config::Output` (tagged by `kind`) — the body
/// accepted by `POST`/`PUT /api/v1/outputs/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum OutputBodyDoc {
    /// RTSP server.
    RtspServer {
        /// Stable operator id; may be omitted (the path id is injected).
        #[serde(default)]
        id: Option<String>,
        /// Mount point (e.g. `/multiview`).
        mount: String,
        /// Video codec (`h264`, `hevc`, …).
        codec: String,
        /// Encode-stage GPU pin.
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection.
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
        /// Per-output presentation orientation (ADR-0089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<OutputOrientationDoc>,
    },
    /// Low-latency HLS packager.
    LlHls {
        /// Stable operator id; may be omitted.
        #[serde(default)]
        id: Option<String>,
        /// Output path.
        path: String,
        /// Video codec.
        codec: String,
        /// Segment duration (ms).
        #[serde(default)]
        segment_ms: Option<u32>,
        /// Encode-stage GPU pin.
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection.
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
        /// Per-output presentation orientation (ADR-0089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<OutputOrientationDoc>,
    },
    /// HLS packager.
    Hls {
        /// Stable operator id; may be omitted.
        #[serde(default)]
        id: Option<String>,
        /// Output path.
        path: String,
        /// Video codec.
        codec: String,
        /// Segment duration (ms).
        #[serde(default)]
        segment_ms: Option<u32>,
        /// Encode-stage GPU pin.
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection.
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
        /// Per-output presentation orientation (ADR-0089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<OutputOrientationDoc>,
    },
    /// NDI output.
    Ndi {
        /// Stable operator id; may be omitted.
        #[serde(default)]
        id: Option<String>,
        /// NDI source name to advertise.
        name: String,
        /// Frame-source GPU pin.
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection.
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
        /// Per-output presentation orientation (ADR-0089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<OutputOrientationDoc>,
    },
    /// RTMP push.
    Rtmp {
        /// Stable operator id; may be omitted.
        #[serde(default)]
        id: Option<String>,
        /// Destination URL.
        url: String,
        /// Video codec.
        codec: String,
        /// Encode-stage GPU pin.
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection.
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
        /// Per-output presentation orientation (ADR-0089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<OutputOrientationDoc>,
    },
    /// SRT push.
    Srt {
        /// Stable operator id; may be omitted.
        #[serde(default)]
        id: Option<String>,
        /// Destination URL.
        url: String,
        /// Video codec.
        codec: String,
        /// Encode-stage GPU pin.
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection.
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
        /// Per-output presentation orientation (ADR-0089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<OutputOrientationDoc>,
    },
    /// RIST push — the open-standard sibling of the SRT push (ADR-0095).
    Rist {
        /// Stable operator id; may be omitted.
        #[serde(default)]
        id: Option<String>,
        /// Destination URL (`rist://host:port`).
        url: String,
        /// Video codec.
        codec: String,
        /// Encode-stage GPU pin.
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection.
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
        /// Per-output presentation orientation (ADR-0089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<OutputOrientationDoc>,
        /// Optional typed RIST options (profile, buffer, PSK encryption, …).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rist: Option<RistOptionsDoc>,
    },
    /// AES67 / ST 2110-30 audio-over-IP send (raw PCM multicast, no encode).
    Aes67 {
        /// Stable operator id; may be omitted.
        #[serde(default)]
        id: Option<String>,
        /// Display name (no mount/path/url to derive one from).
        label: String,
        /// Multicast `group:port` to send to (`[ff3e::1]:5004`).
        multicast: String,
        /// PCM depth: `L24` (Class A interop default) or `L16`.
        #[serde(default)]
        depth: Option<String>,
        /// Packet time in milliseconds (`1` = Class A).
        #[serde(default)]
        ptime_ms: Option<u32>,
        /// Optional PTP domain (`0..=127`).
        #[serde(default)]
        ptp_domain: Option<u8>,
        /// Always absent for AES67 (raw PCM, no encode stage).
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection.
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
        /// Per-output presentation orientation (ADR-0089).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orientation: Option<OutputOrientationDoc>,
    },
    /// Cast output (ADR-0111): an HLS + CMAF fMP4 stream for a Google Cast
    /// receiver, written only while a cast stream is active. It carries an
    /// H.264 picture of at most 1920x1080 at 30 fps (its `format`, else the
    /// canvas), shares another H.264 output's encode when its format, codec
    /// and bit rate are the same, and has no public playback URL.
    Cast {
        /// Stable operator id (required): 1 to 64 characters of
        /// `[A-Za-z0-9_-]`.
        id: String,
        /// The rendition to consume; `h264` (the default) is the only value.
        #[serde(default)]
        codec: Option<String>,
        /// Directory the stream is written to while active; absent means
        /// `<state dir>/cast/<id>`.
        #[serde(default)]
        dir: Option<String>,
        /// Encode-stage GPU pin of the consumed rendition.
        #[serde(default)]
        gpu_pin: Option<DevicePinDoc>,
        /// Per-output audio selection (program audio only; discrete tracks
        /// are rejected).
        #[serde(default)]
        audio: Option<OutputAudioDoc>,
        /// Per-output declarative metadata intent (ADR-0088); a cast stream
        /// carries none of it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<OutputMetadataDoc>,
    },
}

/// `OpenAPI` mirror of `multiview_config::Overlay` — the body accepted by
/// `POST`/`PUT /api/v1/overlays/{id}`.
///
/// Overlay kinds carry a large, kind-dependent parameter set captured verbatim
/// (lossless round-trip), so the schema documents the common envelope and
/// leaves the per-kind extras additive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct OverlayBodyDoc {
    /// Stable overlay id; may be omitted (the path id is injected).
    #[serde(default)]
    pub id: Option<String>,
    /// Overlay kind (`clock`, `label`, `tally_border`, `image`, `subtitle`, …).
    pub kind: String,
    /// Attachment target (`canvas` or a cell id).
    pub target: String,
    /// Stacking order.
    #[serde(default)]
    pub z: i32,
    /// Kind-specific parameters, captured verbatim.
    #[serde(flatten)]
    pub params: serde_json::Map<String, serde_json::Value>,
}

/// `OpenAPI` mirror of `multiview_config::DetectionZone` (normalized
/// sub-rectangle of a tile, `0.0..=1.0` on both axes).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DetectionZoneDoc {
    /// Left edge (fraction of tile width).
    pub x: f32,
    /// Top edge (fraction of tile height).
    pub y: f32,
    /// Width (fraction of tile width).
    pub w: f32,
    /// Height (fraction of tile height).
    pub h: f32,
}

impl Default for DetectionZoneDoc {
    /// The full-frame zone (`x = 0`, `y = 0`, `w = 1`, `h = 1`), mirroring the
    /// config default.
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        }
    }
}

/// `OpenAPI` mirror of `multiview_config::Dwell` (raise/clear debounce
/// milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DwellDoc {
    /// Milliseconds the condition must persist before the alarm **raises**.
    pub up_ms: u32,
    /// Milliseconds the condition must clear before the alarm **clears**.
    pub down_ms: u32,
}

impl Default for DwellDoc {
    /// A symmetric one-second dwell up and down, mirroring the config default.
    fn default() -> Self {
        Self {
            up_ms: 1000,
            down_ms: 1000,
        }
    }
}

/// `OpenAPI` mirror of `multiview_config::LoudnessTarget` (tagged by `kind`,
/// `snake_case`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum LoudnessTargetDoc {
    /// EBU R128 (default integrated target −23.0 LUFS).
    R128 {
        /// Integrated-loudness target in LUFS (e.g. `-23.0`).
        target_lufs: f32,
        /// Maximum permitted true-peak in dBTP (e.g. `-1.0`).
        max_true_peak_dbtp: f32,
    },
    /// ATSC A/85 (default integrated target −24.0 LKFS).
    A85 {
        /// Integrated-loudness target in LKFS (e.g. `-24.0`).
        target_lkfs: f32,
        /// Maximum permitted true-peak in dBTP (e.g. `-2.0`).
        max_true_peak_dbtp: f32,
    },
}

/// `OpenAPI` mirror of `multiview_config::ProbeKind` (tagged by `kind`,
/// `snake_case`, flattened into the probe body).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProbeKindDoc {
    /// Black-picture detection within the zone.
    Black {
        /// Luma ceiling (8-bit, `0..=255`) at or below which a pixel is "black".
        luma_threshold: u8,
        /// Detection zone within the tile (defaults to the full frame).
        #[serde(default)]
        zone: DetectionZoneDoc,
    },
    /// Freeze detection within the zone.
    Freeze {
        /// Inter-frame difference floor (per-mille, `0..=1000`) below which the
        /// picture counts as frozen.
        difference_threshold: u16,
        /// Detection zone within the tile (defaults to the full frame).
        #[serde(default)]
        zone: DetectionZoneDoc,
    },
    /// Silence detection on the cell's audio.
    Silence {
        /// Level ceiling in dBFS at or below which audio counts as silent.
        level_dbfs: f32,
    },
    /// Loudness-violation detection against a compliance target.
    Loudness {
        /// The loudness compliance target.
        target: LoudnessTargetDoc,
    },
}

/// The default probe severity, mirroring the config default
/// (`PerceivedSeverity::Cleared`).
fn default_probe_severity() -> PerceivedSeverityDoc {
    PerceivedSeverityDoc::Cleared
}

/// `OpenAPI` mirror of `multiview_config::Probe` — the body accepted by
/// `POST`/`PUT /api/v1/probes/{id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct ProbeBodyDoc {
    /// Stable probe id; may be omitted (the path id is injected).
    #[serde(default)]
    pub id: Option<String>,
    /// The cell id this probe watches.
    pub cell: String,
    /// The kind-specific payload (`kind` + its fields sit at top level).
    #[serde(flatten)]
    pub kind: ProbeKindDoc,
    /// Dwell windows (raise/clear debounce; defaults to 1 s each way).
    #[serde(default)]
    pub dwell: DwellDoc,
    /// The perceived severity (X.733) asserted when this probe fires.
    #[serde(default = "default_probe_severity")]
    pub severity: PerceivedSeverityDoc,
    /// Whether the alarm latches (held until explicitly reset).
    #[serde(default)]
    pub latched: bool,
}

/// The request envelope for `POST`/`PUT /api/v1/sources/{id}` (`name` + body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct SourceResourceInputDoc {
    /// Human-friendly name.
    pub name: String,
    /// The source document.
    pub body: SourceBodyDoc,
}

/// The request envelope for `POST`/`PUT /api/v1/outputs/{id}` (`name` + body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct OutputResourceInputDoc {
    /// Human-friendly name.
    pub name: String,
    /// The output document.
    pub body: OutputBodyDoc,
}

/// The request envelope for `POST`/`PUT /api/v1/overlays/{id}` (`name` + body).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct OverlayResourceInputDoc {
    /// Human-friendly name.
    pub name: String,
    /// The overlay document.
    pub body: OverlayBodyDoc,
}

/// The request envelope for `POST`/`PUT /api/v1/probes/{id}` (`name` + body).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct ProbeResourceInputDoc {
    /// Human-friendly name.
    pub name: String,
    /// The probe document.
    pub body: ProbeBodyDoc,
}

/// `OpenAPI` mirror of [`multiview_config::DeviceDriver`] (ADR-M008): the
/// compiled-in device-driver families, `snake_case` on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DeviceDriverDoc {
    /// ZowieBox-class network encoder/decoder appliances (requires `address`).
    Zowietek,
    /// Our own display nodes (enrolled keypair identity; `address` optional).
    Displaynode,
    /// Cast media targets (requires `address`).
    Cast,
}

/// `OpenAPI` mirror of the `[devices.auth]` block: a write-only secret reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct DeviceAuthDoc {
    /// A secret-store reference (e.g. `op://Site/foyer-decoder/credentials`);
    /// never plaintext.
    pub secret_ref: String,
}

/// `OpenAPI` mirror of the `[devices.reconnect]` block: supervised-reconnect
/// backoff bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct ReconnectPolicyDoc {
    /// First-retry delay in milliseconds (`>= 1`).
    pub initial_ms: u32,
    /// Backoff ceiling in milliseconds (`initial_ms..=3_600_000`).
    pub max_ms: u32,
}

/// `OpenAPI` mirror of [`multiview_config::Device`] (ADR-M008): the config-as-code
/// managed-device document.
///
/// Serde-equivalent to the config type field-for-field; the runtime status is a
/// separate read-only projection ([`DeviceStatusDoc`]), never carried here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct DeviceBodyDoc {
    /// Stable device id; may be omitted (the path id is injected).
    #[serde(default)]
    pub id: Option<String>,
    /// Human-friendly display name.
    #[serde(default)]
    pub display_name: Option<String>,
    /// The compiled-in driver family managing this device.
    pub driver: DeviceDriverDoc,
    /// Management address, IPv6-first (e.g. `http://[fd00:db8::42]`). Required
    /// for `zowietek`/`cast`; optional for `displaynode`.
    #[serde(default)]
    pub address: Option<String>,
    /// The desired converged work mode (driver vocabulary, e.g. `decoder`).
    #[serde(default)]
    pub desired_mode: Option<String>,
    /// The explicit spare decode index targeted by an index-scoped `zowietek`
    /// decoder convergence (issue #55). Absent ⇒ the driver never guesses an
    /// index and refuses rather than disrupt an unknown decode.
    #[serde(default)]
    pub spare_decode_index: Option<u32>,
    /// The lowercase X.733 severity raised when the device stays offline
    /// (`warning`/`minor`/`major`/`critical`); absent disables the alarm.
    #[serde(default)]
    pub alarm_on_offline: Option<String>,
    /// Write-only credentials (the export emits the ref string only).
    #[serde(default)]
    pub auth: Option<DeviceAuthDoc>,
    /// Supervised-reconnect backoff bounds; absent uses the driver defaults.
    #[serde(default)]
    pub reconnect: Option<ReconnectPolicyDoc>,
}

/// The request envelope for `POST`/`PUT /api/v1/devices/{id}` (`name` + body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct DeviceResourceInputDoc {
    /// Human-friendly name.
    pub name: String,
    /// The device document.
    pub body: DeviceBodyDoc,
}

/// `OpenAPI` mirror of one sync-group member (`{ device, offset_ms }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct SyncMemberDoc {
    /// The member device id (must resolve to a declared device).
    pub device: String,
    /// The per-member presentation offset trim in milliseconds (defaults to 0).
    #[serde(default)]
    pub offset_ms: i64,
}

/// `OpenAPI` mirror of [`multiview_config::SyncGroup`] (ADR-M008/M010): the
/// config-as-code presentation-sync-group document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct SyncGroupBodyDoc {
    /// Stable sync-group id; may be omitted (the path id is injected).
    #[serde(default)]
    pub id: Option<String>,
    /// How the group claims its achieved tier (`auto` = weakest member).
    #[serde(default)]
    pub mode: Option<String>,
    /// The drift-alarm threshold in milliseconds (`1..=10_000`).
    pub target_skew_ms: u32,
    /// The member devices (at least one; `cast` devices are never members).
    pub members: Vec<SyncMemberDoc>,
}

/// The request envelope for `POST`/`PUT /api/v1/sync-groups/{id}` (`name` + body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct SyncGroupResourceInputDoc {
    /// Human-friendly name.
    pub name: String,
    /// The sync-group document.
    pub body: SyncGroupBodyDoc,
}

/// `OpenAPI` mirror of [`multiview_events::DeviceStatus`] (ADR-M008 §2.1): the
/// read-only latest-wins runtime status `GET /devices/{id}/status` returns.
///
/// Serde-equivalent to the event type; runtime telemetry only — never persisted
/// or exported (config-as-code carries the durable desired state).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[non_exhaustive]
pub struct DeviceStatusDoc {
    /// The registry device id this snapshot describes.
    pub device_id: String,
    /// The device's lifecycle state, uppercase on the wire (e.g. `ADOPTING`,
    /// `ONLINE`, `DEGRADED`, `AUTH_FAILED`, `UNREACHABLE`).
    pub state: String,
    /// The device's current converged mode (driver vocabulary), once known.
    #[serde(default)]
    pub mode: Option<String>,
    /// Device-reported temperature (°C), where the vendor exposes it.
    #[serde(default)]
    pub temperature_c: Option<f32>,
    /// Engine monotonic nanoseconds the device last answered, once it has.
    #[serde(default)]
    pub last_seen_ts: Option<i64>,
}

// ---------------------------------------------------------------------------
// Conspect entitlement plane (CONSPECT-1, ADR-0050) — the licence resource the
// `GET /api/v1/licence` endpoint renders. These mirror the
// `multiview_licence` types field-for-field and tag-for-tag; the real handler
// serialises the real `multiview_licence::LicenceStatusView`. A round-trip test
// (`tests/licence.rs`) pins the two shapes together so they cannot drift.
// ---------------------------------------------------------------------------

/// `OpenAPI` mirror of [`multiview_licence::LeaseSource`].
///
/// Serde-equivalent: a unit enum rendered `snake_case` (`online`/`relay`/`file`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LeaseSourceDoc {
    /// Granted by a direct heartbeat to the licence server (35-day term).
    Online,
    /// Granted via an end-to-end-signed mesh relay (a fresh online-equivalent grant).
    Relay,
    /// Provisioned from a signed offline lease file (90-day hard term).
    File,
}

/// `OpenAPI` mirror of [`multiview_licence::HardwareClass`].
///
/// Serde-equivalent: a unit enum rendered `snake_case`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HardwareClassDoc {
    /// A standard single-host deployment.
    Standard,
    /// A datacenter-class host.
    Datacenter,
    /// An edge / appliance-class host.
    Edge,
}

/// `OpenAPI` mirror of [`multiview_licence::GpuLimit`].
///
/// Serde-equivalent: adjacently tagged on `kind`, value under `value`,
/// `snake_case` tags (`{"kind":"unlimited"}` / `{"kind":"limited","value":2}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
#[non_exhaustive]
pub enum GpuLimitDoc {
    /// No GPU cap — the `over_gpu` reason can never fire.
    Unlimited,
    /// At most this many GPUs may be in use before the `over_gpu` reason fires.
    Limited(u32),
}

/// `OpenAPI` mirror of [`multiview_licence::LadderState`] (the seven conditions).
///
/// Serde-equivalent: a unit enum rendered `snake_case`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LadderStateDoc {
    /// Lease valid, within term.
    Compliant,
    /// Past expiry, within the grace window.
    Grace,
    /// Past grace, before the hard bound (config-locked, data only).
    LapsedSoft,
    /// Past the hard bound (watermark + config-lock, data only).
    LapsedHard,
    /// An evaluation/trial grant within its period.
    Evaluation,
    /// The licensed and detected hardware classes disagree.
    ClassMismatch,
    /// More GPUs are in use than the entitlement allows.
    OverGpu,
}

/// `OpenAPI` mirror of [`multiview_licence::EnforcementLevel`].
///
/// Serde-equivalent: a unit enum rendered `kebab-case`. Every level keeps a
/// running program **on air** (ADR-0050 §6.3, invariant #1) — enforcement is
/// data the surface renders, never a control-flow decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum EnforcementLevelDoc {
    /// Lease valid — clean canvas, on air.
    Active,
    /// A warning the operator should act on — clean canvas, on air.
    Warning,
    /// Hot-reconfiguration denied; the running scene keeps playing — on air.
    ConfigLocked,
    /// Corner watermark stamped; reconfiguration denied — on air.
    Watermark,
    /// Creating a **new** engine instance is refused; running instances keep playing.
    BlockNewInstance,
    /// The heartbeat client was compiled out; reported honestly.
    UnlicensedBuild,
}

/// `OpenAPI` mirror of [`multiview_licence::Lease`] (the dated entitlement
/// bounds, ADR-0050 §4).
///
/// Serde-equivalent: the dated fields are RFC 3339 date-time strings (how
/// `chrono`'s `DateTime<Utc>` serialises), the day counts are integers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LeaseDoc {
    /// The opaque lease serial (server-issued; not a hardware identifier).
    pub serial: String,
    /// Where this grant came from (drives the term).
    pub source: LeaseSourceDoc,
    /// When the lease was granted (RFC 3339).
    pub granted_at: String,
    /// When the lease term expires (RFC 3339).
    pub expires_at: String,
    /// The number of grace days that follow expiry.
    pub grace_days: i64,
    /// The end of the grace window (RFC 3339).
    pub grace_until: String,
    /// The absolute hard bound from grant (RFC 3339).
    pub hard_at: String,
    /// When the next heartbeat is due (RFC 3339).
    pub next_contact_due: String,
}

/// `OpenAPI` mirror of `multiview_licence::HardwareClassView` (the
/// licensed-vs-detected class pair).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct HardwareClassViewDoc {
    /// The class the entitlement is licensed for.
    pub licensed: HardwareClassDoc,
    /// The class detected on the machine (a mismatch is a ladder reason).
    pub detected: HardwareClassDoc,
}

/// `OpenAPI` mirror of [`multiview_licence::LicenceStatusView`] — the computed
/// licence resource `GET /api/v1/licence` renders.
///
/// Serde-equivalent to the real view. The `state`/`enforcement` are **computed**
/// (the ladder, off the hot loop); every value keeps a running program on air.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LicenceStatusDoc {
    /// The opaque commercial tier (rendered, never computed).
    pub tier: String,
    /// The computed ladder state (the seven conditions).
    pub state: LadderStateDoc,
    /// The canonical enforcement level derived from the state.
    pub enforcement: EnforcementLevelDoc,
    /// The licensed-vs-detected hardware class.
    pub hardware_class: HardwareClassViewDoc,
    /// The GPU allowance carried by the entitlement.
    pub gpu_limit: GpuLimitDoc,
    /// The number of GPUs currently in use (informs the `over_gpu` reason only).
    pub gpus_in_use: u32,
    /// Whether the engine should deny hot-reconfiguration (derived, S2).
    pub config_locked: bool,
    /// Whether the engine should stamp a corner watermark (derived, S3).
    pub watermark: bool,
    /// Whether the startup gate should refuse a new engine instance (S1).
    pub blocks_new_instances: bool,
    /// The dated lease this status reflects.
    pub lease: LeaseDoc,
    /// Machine-readable reason codes the UI renders.
    pub reasons: Vec<String>,
}

/// `OpenAPI` body of a successful `POST /api/v1/licence/lease` install: the
/// installed lease's serial + its `valid_to` (the lease's `expires_at`, RFC
/// 3339). Mirrors the [`crate::routes::licence::LeaseInstalled`] handler shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseInstalledDoc {
    /// The serial of the lease that was verified + installed.
    pub serial: String,
    /// The instant the installed lease term expires (RFC 3339).
    pub valid_to: String,
}

/// `OpenAPI` mirror of [`multiview_mesh::DiscoveryMode`] (Conspect, ADR-0051 §2).
///
/// Serde-equivalent: a unit enum rendered `snake_case`. There is exactly **one**
/// value — `always_on` — and no way to set any other: discovery runs whenever the
/// account plane runs (the spec's *locked* row, no off switch exists).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DiscoveryModeDoc {
    /// Discovery is always on (the only value).
    AlwaysOn,
}

/// `OpenAPI` mirror of [`multiview_mesh::MeshRole`] (Conspect, ADR-0051 §4).
///
/// Serde-equivalent: **internally tagged** on `kind` (`direct`/`relay`/`leaf`,
/// kebab) — never untagged (conventions §5). The `leaf` variant carries the `via`
/// peer (a salted-digest hex id) it leafs its heartbeat through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum MeshRoleDoc {
    /// Own internet path; not relaying for neighbours.
    Direct,
    /// Online and opted-in to relay an offline neighbour's heartbeat.
    Relay,
    /// Offline; leafing through an adopted relaying neighbour.
    Leaf {
        /// The peer this machine relays its heartbeat through (salted-digest hex
        /// id — never a raw identifier).
        via: String,
    },
}

/// `OpenAPI` mirror of [`multiview_mesh::MeshStatus`] — the always-on mesh
/// discovery + relay summary `GET /api/v1/mesh/status` (and the `PUT
/// /api/v1/mesh/relay` reply) renders.
///
/// Serde-equivalent to the real status (pinned byte-for-byte by a round-trip test
/// in `tests/mesh.rs`). The mesh crate carries no `utoipa` dependency, so this
/// module owns the `OpenAPI` contract. Discovery is always-on (no off switch);
/// `via` is present only when the role is `leaf`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct MeshStatusDoc {
    /// Discovery is always-on (the only value; no off switch exists).
    pub discovery: DiscoveryModeDoc,
    /// Whether this machine relays neighbours' heartbeats (the opt-in toggle).
    pub relay_enabled: bool,
    /// The computed mesh role (`direct`/`relay`/`leaf`).
    pub role: MeshRoleDoc,
    /// The peer this machine leafs through, present only when the role is `leaf`
    /// (a salted-digest hex id).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub via: Option<String>,
    /// How many peers are in the untrusted discovered-peer inventory.
    pub peers_count: usize,
}

/// `OpenAPI` mirror of [`multiview_mesh::Peer`] — a single entry in the untrusted
/// discovered-peer inventory `GET /api/v1/mesh/peers` returns.
///
/// Serde-equivalent to the real peer. The `key` is the salted-digest **hex** id
/// (64 chars, never a raw identifier — brief §8); `name` is present only once the
/// operator has confirm-adopted + named the peer; `last_seen` is whole seconds;
/// `relaying_for_us` is an operator-set adoption flag, never auto (the peer is
/// **untrusted** until explicitly confirm-adopted — ADR-0041 doctrine).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct MeshPeerDoc {
    /// The peer's salted-digest id (64-char lowercase hex; never a raw identifier).
    pub key: String,
    /// An operator-assigned name, present only once the peer is adopted + named.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub name: Option<String>,
    /// Whether the peer advertised itself as claimed (observed from the announce).
    pub claimed: bool,
    /// The whole-seconds monotonic instant the peer was last seen.
    pub last_seen: u64,
    /// Whether THIS machine relays for the peer — set only by explicit operator
    /// confirm-adopt, never by observation (untrusted inventory).
    pub relaying_for_us: bool,
}

/// `OpenAPI` mirror of [`multiview_telemetry::LogLevel`] (ADR-0060): the five
/// `tracing` severities. Serde-equivalent: a unit enum rendered lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum LogLevelDoc {
    /// `tracing::Level::TRACE`.
    Trace,
    /// `tracing::Level::DEBUG`.
    Debug,
    /// `tracing::Level::INFO`.
    Info,
    /// `tracing::Level::WARN`.
    Warn,
    /// `tracing::Level::ERROR`.
    Error,
}

/// `OpenAPI` mirror of [`multiview_telemetry::LogResourceKind`] (ADR-0060 §2.2):
/// the resource a log record is attributed to. Serde-equivalent: a unit enum
/// rendered `snake_case`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LogResourceKindDoc {
    /// An ingest source (`Source.id`).
    Source,
    /// An output sink (`Output.id`).
    Output,
    /// A layout / hot-reconfig operation (`Layout.id`).
    Layout,
    /// The protected output core's own rare program-level events.
    Program,
    /// A managed device (`Device.id`).
    Device,
}

/// `OpenAPI` mirror of [`multiview_telemetry::LogRecord`] — one structured
/// record in the `GET /api/v1/logs` tail (ADR-0060 §2.3).
///
/// Serde-equivalent field-for-field to the real record: the optional resource
/// attribution (`run_id` / `resource_kind` / `resource_id` / `label`), the libav
/// `component` / `repeated`, and the always-present `seq` / `timestamp_ms` /
/// `level` / `target` / `message`. Optionals are omitted when absent — an
/// unattributed line carries no `resource_id` (honesty over a wrong id, §3.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LogRecordDoc {
    /// Monotonic capture sequence number (the cursor for the `since` filter).
    pub seq: u64,
    /// Wall-clock capture time, milliseconds since the Unix epoch.
    pub timestamp_ms: u64,
    /// The record's severity.
    pub level: LogLevelDoc,
    /// The `tracing` target (e.g. `libav`, `multiview_engine`).
    pub target: String,
    /// The rendered event message.
    pub message: String,
    /// The process run id, when configured.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub run_id: Option<String>,
    /// The resource kind this record is attributed to, if any.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resource_kind: Option<LogResourceKindDoc>,
    /// The stable config resource id this record is attributed to, if any.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resource_id: Option<String>,
    /// The resource's human label, if the span carried one.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub label: Option<String>,
    /// The libav component class (`hevc`, `hls`), for bridge records.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub component: Option<String>,
    /// The coalesced suppressed-repeat count, when a bridge record flushes a
    /// summary.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub repeated: Option<u64>,
}

/// `OpenAPI` mirror of `multiview_config::schema::EventAutomationRule` (ADR-0183).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct EventAutomationRuleDoc {
    /// Whether the rule acts (default `false`). Use the arm/disarm routes.
    #[serde(default)]
    pub armed: bool,
    /// What to take at break start.
    pub on_break_start: BreakStartActionDoc,
    /// Restore the pre-break routing at the confirmed end (default `true`).
    #[serde(default)]
    pub restore_on_end: Option<bool>,
    /// Watchdog seconds (1..=86400, default 600).
    #[serde(default)]
    pub max_duration_s: Option<u32>,
    /// Optional `http://` hook that receives a `POST` on break start/end.
    #[serde(default)]
    pub webhook_url: Option<String>,
}
/// `OpenAPI` mirror of `multiview_config::schema::BreakStartAction`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BreakStartActionDoc {
    /// `swap_cell` (cells only) or `route_program` (cells + program audio).
    pub action: BreakActionKindDoc,
    /// A source id, or `bars` / `bars_tone`.
    pub target: String,
    /// Cells to replace; absent = every cell showing the source.
    #[serde(default)]
    pub cells: Option<Vec<String>>,
}
/// `OpenAPI` mirror of `multiview_config::schema::BreakActionKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BreakActionKindDoc {
    /// Swap the cell(s) showing the source.
    SwapCell,
    /// Swap the cell(s) and re-point the source's program-bus audio.
    RouteProgram,
}

/// `OpenAPI` mirror of [`multiview_config::playback::PlaybackUrl`] — one
/// viewer playback URL (or no-URL note) for an output
/// (`GET /api/v1/outputs/{id}/playback`, ADR-0101).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlaybackUrlDoc {
    /// Short human label, e.g. `"SRT (caller)"` or `"HLS playlist"`.
    pub label: String,
    /// The URL a viewer pastes into VLC/ffplay/a browser. Absent when this
    /// output has no viewer-reachable address — see `notes` for why.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub url: Option<String>,
    /// Extra operator-facing notes: an encryption-passphrase reminder, a
    /// redacted push destination, a missing-host explanation. Never a secret.
    #[serde(default)]
    pub notes: Vec<String>,
    /// The exact shell command an operator pastes to open this URL in VLC
    /// (`None` when [`url`](Self::url) is `None`). For an SRT row this is
    /// VLC's own `vlc --srt-latency=<ms> srt://host:port` form — NOT
    /// `vlc <url>` — because VLC's `srt://` access does not read the
    /// ffmpeg-style `latency=`/`streamid=` URL query options; every other
    /// kind uses `vlc <url>`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub vlc_command: Option<String>,
}

/// `OpenAPI` mirror of the `GET /api/v1/outputs/{id}/playback` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OutputPlaybackResponseDoc {
    /// This output's viewer playback URL(s) (one or more; a push-only
    /// transport returns a single no-URL entry with an explanatory note).
    pub urls: Vec<PlaybackUrlDoc>,
}

/// Live link state of a push output (SRT / RTMP / RIST / UDP) — the body of
/// `GET /api/v1/outputs/{id}/link`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OutputLinkDoc {
    /// `idle` / `connecting` / `listening` / `connected` / `reconnecting`.
    pub state: String,
    /// `caller` or `listener`.
    pub mode: String,
    /// `srt` / `rtmp` / `rist` / `udp`.
    pub transport: String,
    /// The (redacted) destination or bind URL.
    pub url: String,
    /// Peers attached right now.
    pub clients: u64,
    /// Peer sessions established this run.
    pub sessions: u64,
    /// Packets dropped for this output, for any reason: the sum of the four
    /// reason counters below.
    pub dropped: u64,
    /// Packets discarded because no peer was attached (a listener waiting for a
    /// caller, or a caller between sessions). Expected and benign.
    pub discarded_no_client: u64,
    /// Packets discarded while a fresh session waited for its first video
    /// keyframe. Expected and benign: the link is fine, the decoder is simply
    /// not started yet.
    pub discarded_awaiting_keyframe: u64,
    /// Packets lost to a slow peer: its bounded-queue overflow, plus every
    /// packet held until it is re-admitted on the next video keyframe (audio
    /// and non-IDR video alike). A real delivery failure.
    pub dropped_slow_peer: u64,
    /// Packets dropped upstream of the distributor (the producer shed a packet
    /// or held its post-loss gate).
    pub dropped_upstream: u64,
    /// Packets written to peers.
    pub written: u64,
    /// The current link error, if any since the last successful connect. Never
    /// a peer session ending (that is `last_session_error`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// How the most recent peer session ended, when it ended with an error and
    /// no newer peer is attached. Historical context, not current link health.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session_error: Option<String>,
    /// Attached peer addresses: an SRT listener's callers, or a caller's target.
    pub peers: Vec<String>,
}

/// `OpenAPI` mirror of [`multiview_core::switcher::WipePattern`] (ADR-0112 §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WipePatternDoc {
    /// A straight vertical edge sweeping left to right (horizontal wipe).
    LinearEdge,
    /// A straight horizontal edge sweeping top to bottom (vertical wipe).
    Vertical,
    /// A diagonal edge sweeping from the top-left to the bottom-right corner.
    Diagonal,
    /// A rectangle growing from the pattern origin.
    Box,
    /// A circle/ring growing from the pattern origin.
    Circle,
}

/// `OpenAPI` mirror of [`multiview_core::switcher::DveDirection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DveDirectionDoc {
    /// Travel toward the left edge.
    Left,
    /// Travel toward the right edge.
    Right,
    /// Travel toward the top edge.
    Up,
    /// Travel toward the bottom edge.
    Down,
}

/// `OpenAPI` mirror of the dip switch point: an exact rational `num/den`
/// strictly inside `(0, 1)`. Unknown fields are refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SwitchPointDoc {
    /// Numerator.
    pub num: i64,
    /// Denominator.
    pub den: i64,
}

fn default_switch_point_doc() -> SwitchPointDoc {
    SwitchPointDoc { num: 1, den: 2 }
}

fn default_position_xy_doc() -> [f32; 2] {
    [0.5, 0.5]
}

/// `OpenAPI` mirror of [`multiview_core::switcher::TransitionDescriptor`]
/// (ADR-0055 §3, ADR-0112 §4).
///
/// Serde-equivalent: internally tagged on `kind`, `snake_case`, unknown
/// fields (and fields of another kind) refused. Durations (`rate`, …) are
/// whole output frames, at least 1; colours are `"#rgb"`/`"#rrggbb"`.
/// The control API selects only what the Program drive renders (`cut`,
/// `mix`, `dip` to a colour, `wipe` without `flip_flop`/`border_fill_source`,
/// `stinger` through a configured media player) with a rate and stinger
/// frame counts of at most 1000 frames; the DVE kinds are documented because
/// the engine's descriptor carries them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum TransitionDescriptorDoc {
    /// Atomic frame-boundary swap.
    Cut,
    /// Dissolve.
    Mix {
        /// Duration in output frames.
        #[schema(minimum = 1)]
        rate: u32,
    },
    /// Two chained mixes through a solid colour (or, not rendered yet, a source).
    Dip {
        /// Duration in output frames (at least 2).
        #[schema(minimum = 2)]
        rate: u32,
        /// Source dipped through (refused: not rendered yet).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dip_source: Option<String>,
        /// The colour dipped through, `"#rrggbb"`; absent means black.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        /// Where the outgoing/incoming swap happens; default `1/2`.
        #[serde(default = "default_switch_point_doc")]
        switch_point: SwitchPointDoc,
    },
    /// Masked wipe.
    Wipe {
        /// The mask shape.
        pattern: WipePatternDoc,
        /// Duration in output frames.
        #[schema(minimum = 1)]
        rate: u32,
        /// Edge softness, a fraction of the canvas height in `[0, 1]`.
        #[serde(default)]
        #[schema(minimum = 0, maximum = 1)]
        softness: f32,
        /// Border band width, a fraction of the canvas height in `[0, 1]`.
        #[serde(default)]
        #[schema(minimum = 0, maximum = 1)]
        border_width: f32,
        /// Source filling the border band (refused: not rendered yet).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        border_fill_source: Option<String>,
        /// Border band colour, `"#rrggbb"`; absent means no band.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        border_color: Option<String>,
        /// Box/circle origin `[x, y]`, each in `[0, 1]`; default centre.
        #[serde(default = "default_position_xy_doc")]
        position_xy: [f32; 2],
        /// Mirror the travel direction.
        #[serde(default)]
        reverse: bool,
        /// Alternate the direction on successive takes (refused: not rendered yet).
        #[serde(default)]
        flip_flop: bool,
    },
    /// Animated translate (not rendered yet).
    DvePush {
        /// Travel direction.
        direction: DveDirectionDoc,
        /// Duration in output frames.
        #[schema(minimum = 1)]
        rate: u32,
    },
    /// Animated scale (not rendered yet).
    DveSqueeze {
        /// Travel direction.
        direction: DveDirectionDoc,
        /// Duration in output frames.
        #[schema(minimum = 1)]
        rate: u32,
    },
    /// Media transition: a media-player clip rolled over Program while the
    /// take happens under it (ADR-0112 §5).
    Stinger {
        /// A configured media player's id (`GET /api/v1/media/players`).
        player: String,
        /// Frames from the AUTO to the clip's first frame (the player is cued
        /// and played on the AUTO's tick).
        #[schema(minimum = 1, maximum = 1000)]
        pre_roll: u32,
        /// Clip length in frames: how long it is drawn over Program.
        #[schema(minimum = 1, maximum = 1000)]
        clip_duration: u32,
        /// Clip frame the underlying mix starts on.
        #[schema(minimum = 1, maximum = 1000)]
        trigger_point: u32,
        /// Mix window in frames (`1` is a cut); `trigger_point + mix_rate <=
        /// clip_duration`.
        #[schema(minimum = 1, maximum = 1000)]
        mix_rate: u32,
    },
}

/// A keyer rectangle in pixels (`fly` in canvas pixels, `mask` in
/// fill-source pixels); mirrors `multiview_config::KeyerRect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyerRectDoc {
    /// Left column.
    pub x: u32,
    /// Top row.
    pub y: u32,
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}

/// A picture size in pixels; mirrors `multiview_config::KeyerSize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyerSizeDoc {
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}
