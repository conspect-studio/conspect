//! The `MoQ` ingest lease wire types and their `OpenAPI` documentation.
//!
//! Ungated, so the published spec (built without `moq-transport`) documents the
//! contract publishers code against. The handlers live in
//! `routes::moq_publish` behind the `moq-transport` feature.

/// The lease a publisher dials. Secret-bearing (`url`), so not `Debug`.
#[derive(serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MoqPublishLease {
    /// Lease identifier (status / DELETE path segment).
    pub lease_id: String,
    /// Per-source generation (required by DELETE).
    pub generation: u64,
    /// Dial exactly this URL: WebTransport, `reconnect = false`. Carries the
    /// single-use ticket; never log it.
    pub url: String,
    /// The broadcast path to publish: the source id.
    pub broadcast: String,
    /// The `MoQ` protocol the endpoint speaks.
    pub protocol: String,
    /// What may be published.
    pub tracks: MoqPublishTracks,
    /// Milliseconds the ticket stays claimable.
    pub ticket_expires_in_ms: u64,
    /// The session cut-off (RFC 3339).
    pub expires_at: String,
    /// Milliseconds until the cut-off.
    pub expires_in_ms: u64,
}

/// Granted kinds.
#[derive(Debug, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MoqPublishTracks {
    /// One H.264 video rendition.
    pub camera: bool,
    /// One Opus or AAC-LC audio rendition.
    pub mic: bool,
}

/// What the engine is receiving from the publisher.
#[derive(Debug, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MoqPublishStatus {
    /// Lease identifier.
    pub lease_id: String,
    /// Generation.
    pub generation: u64,
    /// `waiting` | `connected` | `receiving` | `ended`.
    pub state: &'static str,
    /// Kinds decoded within the last 2 s.
    pub receiving: MoqPublishReceiving,
    /// At least one keyframe decoded this session.
    pub decoded_keyframe: bool,
    /// Units the bounded ingest ring dropped.
    pub dropped_units: u64,
    /// Milliseconds since the last decoded unit.
    pub last_media_ms_ago: Option<u64>,
    /// Per-source tally (`unknown` until the engine reports it).
    pub tally: &'static str,
    /// Waits for a person: `taken_over` | `operator_ended` | `member_removed` |
    /// `engine_unlinked`. Retry: `closed` | `superseded` (own redial) |
    /// `stopped` (own DELETE) | `revoked` | `expired` (ticket never used) |
    /// `refused` | `shutdown`.
    pub end_reason: Option<&'static str>,
    /// The policy refusal, when `end_reason` is `refused`.
    pub refusal: Option<&'static str>,
    /// The latest runtime degradation in the last 5 s, while live: media was
    /// dropped and resynced at the next keyframe, the session kept
    /// (`frame_too_large` | `resolution_too_high` | `frame_rate_too_high` |
    /// `decode_error` | `overflow` | `timestamp_jump`).
    pub degraded: Option<&'static str>,
    /// How far behind real time this source is played, in ms (sound and
    /// picture): a network dropout up to this long is ridden out unheard.
    pub lead_ms: u64,
    /// Audio re-anchors this session (the first anchor included).
    pub audio_reanchors: u64,
    /// Audio that arrived behind the programme this session (stalls longer
    /// than `lead_ms`) and was discarded, in ms. Rising: the link stalls
    /// longer than the lead (raise it, or fix the link).
    pub audio_late_discarded_ms: u64,
    /// Once ended without an explicit stop: milliseconds the source stays
    /// reserved for this publisher to redial (`null` otherwise).
    pub reserved_ms: Option<u64>,
}

/// Per-kind media confirmation.
#[derive(Debug, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MoqPublishReceiving {
    /// Video decoded within the last 2 s.
    pub video: bool,
    /// Audio decoded within the last 2 s.
    pub audio: bool,
}

/// DELETE acknowledgement.
#[derive(Debug, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MoqPublishRevoked {
    /// Lease identifier.
    pub lease_id: String,
    /// Generation.
    pub generation: u64,
    /// Always `true`: the live session's fence fired.
    pub revoked: bool,
}

/// Documentation-only operation stubs: the handlers are in `routes::moq_publish`.
#[cfg(feature = "openapi")]
#[allow(dead_code, clippy::unused_async, missing_docs)]
pub(crate) mod doc {
    #[utoipa::path(
    post,
    path = "/api/v1/sources/{id}/moq-publish",
    tag = "sources",
    params(("id" = String, Path, description = "The moq source id.")),
    responses(
        (status = 201, description = "Lease: dial `url` once (single-use ticket).", body = super::MoqPublishLease),
        (status = 401, description = "Missing or unrecognised credential.", body = crate::problem::Problem),
        (status = 403, description = "The credential may not publish to this source.", body = crate::problem::Problem),
        (status = 404, description = "Not a moq source.", body = crate::problem::Problem),
        (status = 409, description = "A different publisher is live.", body = crate::problem::Problem),
        (status = 429, description = "Too many unclaimed tickets.", body = crate::problem::Problem),
        (status = 503, description = "MoQ ingest unavailable.", body = crate::problem::Problem),
    ),
    security(("bearer_auth" = [])),
    )]
    pub(crate) async fn moq_publish_open() {}

    #[utoipa::path(
    get,
    path = "/api/v1/sources/{id}/moq-publish/{lease_id}",
    tag = "sources",
    params(
        ("id" = String, Path, description = "The moq source id."),
        ("lease_id" = String, Path, description = "The lease id."),
    ),
    responses(
        (status = 200, description = "What the engine receives.", body = super::MoqPublishStatus),
        (status = 401, description = "Missing credential.", body = crate::problem::Problem),
        (status = 403, description = "Not for this source.", body = crate::problem::Problem),
        (status = 404, description = "Unknown lease.", body = crate::problem::Problem),
    ),
    security(("bearer_auth" = [])),
    )]
    pub(crate) async fn moq_publish_status() {}

    #[utoipa::path(
    delete,
    path = "/api/v1/sources/{id}/moq-publish/{lease_id}",
    tag = "sources",
    params(
        ("id" = String, Path, description = "The moq source id."),
        ("lease_id" = String, Path, description = "The lease id."),
        ("generation" = u64, Query, description = "The lease generation."),
    ),
    responses(
        (status = 200, description = "Lease ended; its live session is closed.", body = super::MoqPublishRevoked),
        (status = 401, description = "Missing credential.", body = crate::problem::Problem),
        (status = 403, description = "Not for this source.", body = crate::problem::Problem),
        (status = 404, description = "Unknown lease or generation.", body = crate::problem::Problem),
    ),
    security(("bearer_auth" = [])),
    )]
    pub(crate) async fn moq_publish_close() {}
}
