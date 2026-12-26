//! The per-stream **crosspoint routing** surface under `/api/v1/routing`
//! (ADR-0034 §9 / RT-11).
//!
//! * `POST /api/v1/routing/plan` — classify a crosspoint take **without**
//!   applying. Returns the #11 class (`class1` / `reset_lite` / `class2`) + a
//!   coerced-degradation flag (invariant #11: the class is surfaced *before* the
//!   take).
//! * `POST /api/v1/routing/{video|audio|subtitle}/take` — resolve the class,
//!   submit the matching `Command::Route*` on the engine command bus, and return
//!   **`200 {class, applied}`** for a hot non-audio re-point vs
//!   **`202 {operation_id}`** for audio admission or a Class-2 migration.
//!
//! Reuses [`submit_accepted`](crate::routes::submit_accepted) so every take
//! inherits the `Idempotency-Key` dedupe, the RFC 9457 `problem+json` errors, the
//! BOLA [`authorize_object`](crate::auth::authorize_object) per-destination guard,
//! and the shed-to-`503` non-blocking submit (invariant #10 — a full bus never
//! blocks the engine). The classifier reads the source's
//! [`StreamInventory`](multiview_core::stream::StreamInventory) from the
//! **off-engine** cached snapshot (inv #10), never the output-clock thread.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use multiview_config::routing::StreamRef;
use multiview_core::stream::{
    StableStreamId, StreamDescriptor, StreamDetail, StreamInventory, StreamKind,
};
use serde::{Deserialize, Serialize};

use crate::audit::AuditAction;
use crate::auth::{Action, Principal};
use crate::command::{Command, OperationId};
use crate::concurrency::IdempotencyKey;
use crate::error::{ControlError, ControlResult};
use crate::routes::submit_accepted;
use crate::routing::{
    classify, DestinationProfile, RouteClass, RoutePlan, RouteRequest, RouteTarget,
};
use crate::state::AppState;

/// The body of a `POST /routing/plan` or `/routing/{kind}/take` request.
///
/// Carries the destination + source, plus optional classifier hints used when the
/// engine snapshot does not (yet) carry the source inventory or the destination's
/// pinned params (so a plan/take is classifiable before the first probe):
///
/// * `source_channels` — the source audio track's channel count (used for the
///   discrete-track layout comparison when the inventory is absent);
/// * `coerce` — the operator confirms a down/up-mix to the destination's pinned
///   layout (turns a would-be Class-2 audio mismatch into Class-1-with-degradation);
/// * `primed` — whether the video target source is warm (absent ⇒ assumed primed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RouteTakeRequest {
    /// The destination the take re-points.
    #[cfg_attr(feature = "openapi", schema(value_type = crate::openapi_schemas::RouteTargetDoc))]
    pub target: RouteTarget,
    /// The source elementary stream feeding the destination.
    #[cfg_attr(feature = "openapi", schema(value_type = crate::openapi_schemas::StreamRefDoc))]
    pub source: StreamRef,
    /// Optional source audio channel-count hint (discrete-track layout compare).
    #[serde(default)]
    pub source_channels: Option<u16>,
    /// Optional operator-confirmed coercion to the pinned layout.
    #[serde(default)]
    pub coerce: bool,
    /// Optional video-target priming hint (absent ⇒ assumed primed).
    #[serde(default)]
    pub primed: Option<bool>,
}

/// The `200` body of a hot (Class-1 / Reset-lite) `/routing/{kind}/take`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct TakeApplied {
    /// The #11 class the take resolved to (`class1` / `reset_lite`).
    pub class: RouteClass,
    /// Always `true` for a hot take (the route command was submitted).
    pub applied: bool,
    /// Whether the take was coerced to Class-1 with a down/up-mix degradation.
    pub coerced: bool,
    /// The operation id correlating the take's outcome on the realtime stream.
    pub operation_id: String,
}

/// The label of the destination resource for BOLA / audit / `404`s.
const ROUTING_KIND: &str = "crosspoint";

/// `POST /api/v1/routing/plan` — classify a crosspoint take without applying
/// (role: read; per-destination authz). Returns the #11 [`RoutePlan`].
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/routing/plan",
        tag = "routing",
        request_body = RoutingPlanRequestDoc,
        responses(
            (status = 200, description = "A crosspoint: the #11 classification (class1/reset_lite/class2 + coerced). An output target (`target.kind = output`): an `OutputPlan` with cost and refusals.", body = RoutingPlanResponseDoc),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not authorized to plan this crosspoint (an output target: object AND output axis).", body = crate::problem::Problem),
            (status = 503, description = "`engine-busy`: an output target's `{layout}` feed could not be read now (every layout-read slot is in use); retry.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn plan_route(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<serde_json::Value>,
) -> ControlResult<Response> {
    // Discriminate on the explicit `target.kind` tag (never serde untagged):
    // `output` selects the output-feed request, anything else the crosspoint.
    let kind = body
        .get("target")
        .and_then(|t| t.get("kind"))
        .and_then(serde_json::Value::as_str);
    if kind == Some("output") {
        principal.role.require(Action::Read)?;
        let req: super::output_routing::OutputRouteRequest = serde_json::from_value(body)
            .map_err(|e| ControlError::Validation(format!("output plan body: {e}")))?;
        return super::output_routing::plan_output(&state, &principal, &req).await;
    }
    let req: RouteTakeRequest = serde_json::from_value(body)
        .map_err(|e| ControlError::Validation(format!("plan body: {e}")))?;
    principal.role.require(Action::Read)?;
    crate::auth::authorize_object(&principal, destination_id(&req.target))?;
    // Per-object authz on the SOURCE too (BOLA, SEC-09): classifying a take reads
    // the source's stream inventory, so a scoped principal may plan only sources
    // within its object allowlist (a missing/out-of-scope id fails closed).
    crate::auth::authorize_object(&principal, &req.source.input_id)?;
    let plan = classify_request(&state, &req);
    Ok((StatusCode::OK, Json(plan)).into_response())
}

/// `POST /api/v1/routing/{kind}/take` — take (apply) a crosspoint (role: write;
/// per-destination authz; Idempotency-Key). `200 {class, applied}` for a hot
/// non-audio re-point; `202 {operation_id}` for audio admission or Class-2.
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/routing/{kind}/take",
        tag = "routing",
        params(("kind" = String, Path, description = "Crosspoint kind: video | audio | subtitle.")),
        request_body = RouteTakeRequest,
        responses(
            (status = 200, description = "A hot non-audio Class-1/Reset-lite re-point was submitted.", body = TakeApplied),
            (status = 202, description = "Audio take queued (not confirmed by bake), or Class-2 migration accepted.", body = crate::routes::AcceptedBody),
            (status = 400, description = "The path kind does not match the target kind.", body = crate::problem::Problem),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not authorized to take this crosspoint.", body = crate::problem::Problem),
            (status = 404, description = "Unknown crosspoint kind.", body = crate::problem::Problem),
            (status = 422, description = "`switcher-owns-program`: a video→cell take while a switcher M/E is declared (Program is the M/E bus and the take would not change the stored layout; edit the stored layout with `PUT /api/v1/layouts/{id}` or use a switcher select). Refused before the Idempotency-Key is reserved.", body = crate::problem::Problem),
            (status = 503, description = "Engine command bus or audio repoint backlog at capacity; shed.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn take_route(
    State(state): State<AppState>,
    principal: Principal,
    idem: IdempotencyKey,
    Path(kind): Path<String>,
    Json(req): Json<RouteTakeRequest>,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    // The path kind must address one of the known crosspoint kinds, and must
    // agree with the target's kind (a `/audio/take` cannot re-point a video cell).
    let path_kind = CrosspointKind::parse(&kind).ok_or_else(|| ControlError::NotFound {
        kind: ROUTING_KIND,
        id: kind.clone(),
    })?;
    if path_kind != CrosspointKind::of_target(&req.target) {
        return Err(ControlError::Validation(format!(
            "routing/{kind}/take target is not a {kind} crosspoint"
        )));
    }
    let destination = destination_id(&req.target).to_owned();
    crate::auth::authorize_object(&principal, &destination)?;
    // Per-object authz on the SOURCE too (BOLA, SEC-09): a take routes the source
    // input onto the destination, so a scoped principal may route only sources
    // within its object allowlist — checked before any classify/submit side effect
    // (a missing/out-of-scope id fails closed).
    crate::auth::authorize_object(&principal, &req.source.input_id)?;
    // #307 review M1: a video→cell take under a switcher M/E would change
    // neither Program nor the stored layout — refused after authorization and
    // before the idempotency reservation. Audio/subtitle takes are unaffected.
    if matches!(req.target, RouteTarget::VideoCell { .. })
        && crate::routes::switcher_declared(&state)?
    {
        return Err(ControlError::SwitcherOwnsCells("a video→cell route take"));
    }

    // Classify against the destination's pinned params (inv #11: surfaced first).
    let plan = classify_request(&state, &req);

    // Build the route command for the engine command bus, then submit it
    // non-blocking (idempotency + shed-503 via `submit_accepted`).
    let source = req.source.clone();
    let target = req.target.clone();
    let audio = matches!(
        target,
        RouteTarget::AudioProgramBus { .. } | RouteTarget::AudioDiscreteTrack { .. }
    );
    let response = {
        // An overlapping same-key retry must not replay a reservation still
        // subject to rollback on Full. No await or engine-side lock here.
        let _submission = (audio && idem.0.is_some()).then(|| {
            state
                .idempotency
                .audio_submission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        submit_accepted(&state, &idem, |op| {
            build_route_command(op, &target, &source)
        })?
    };
    state.audit(
        &principal.key_id,
        AuditAction::Command,
        ROUTING_KIND,
        &destination,
        Some(serde_json::json!({
            "command": "route_take",
            "class": plan.class.as_str(),
            "coerced": plan.coerced,
        })),
    );

    // A Class-2 migration is asynchronous: return the `202 Accepted` body
    // `submit_accepted` produced (carrying the operation id). A hot Class-1 /
    // Reset-lite re-point applies at the next frame boundary: surface `200`
    // with the class + applied flag, reusing the same submitted operation id.
    // Audio is admission only, even when classified hot (#588).
    if audio || plan.class == RouteClass::Class2 {
        return Ok(response);
    }
    let operation_id = accepted_operation_id(response).await?;
    let body = TakeApplied {
        class: plan.class,
        applied: true,
        coerced: plan.coerced,
        operation_id,
    };
    Ok((StatusCode::OK, Json(body)).into_response())
}

/// Re-read the `operation_id` `submit_accepted` minted from its `202` body, so a
/// hot take can echo the same id on its `200` (idempotency replay included). The
/// body is the crate's own `AcceptedBody` JSON; a malformed one is a loud
/// repository error rather than a panic.
async fn accepted_operation_id(response: Response) -> Result<String, ControlError> {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .map_err(|e| ControlError::Repository(format!("reading the accepted body: {e}")))?;
    let body: crate::routes::AcceptedBody = serde_json::from_slice(&bytes)
        .map_err(|e| ControlError::Repository(format!("parsing the accepted body: {e}")))?;
    Ok(body.operation_id)
}

/// Build the `Command::Route*` a crosspoint take submits, desugaring the target +
/// source into the matching per-stream route command (ADR-0034 / RT-11).
fn build_route_command(op: OperationId, target: &RouteTarget, source: &StreamRef) -> Command {
    match target {
        RouteTarget::VideoCell { cell } => Command::RouteVideo {
            op,
            cell: cell.clone(),
            source: source.clone(),
        },
        RouteTarget::AudioProgramBus { channel } => Command::RouteAudio {
            op,
            target: channel.clone(),
            source: source.clone(),
            gain_db: 0.0,
            mute: false,
        },
        RouteTarget::AudioDiscreteTrack { track, .. } => Command::RouteAudio {
            op,
            target: track.clone(),
            source: source.clone(),
            gain_db: 0.0,
            mute: false,
        },
        RouteTarget::SubtitleLayer { layer } => Command::RouteSubtitle {
            op,
            layer: layer.clone(),
            source: source.clone(),
        },
    }
}

/// Classify a take request: resolve the source inventory (from the off-engine
/// snapshot, else a hint-built synthetic one) + the destination profile, then run
/// the #11 [`classify`].
fn classify_request(state: &AppState, req: &RouteTakeRequest) -> RoutePlan {
    let inventory = source_inventory(state, req);
    let dest = destination_profile(req);
    let domain = RouteRequest {
        target: req.target.clone(),
        source: req.source.clone(),
    };
    classify(&domain, &inventory, &dest)
}

/// The source input's [`StreamInventory`] for classification: the cached
/// off-engine snapshot entry (inv #10) when present, else a synthetic inventory
/// built from the `source_channels` hint so a pre-probe take is still
/// classifiable. Falls back to an empty inventory (the classifier then treats an
/// unknown source layout as the absorbing case).
fn source_inventory(state: &AppState, req: &RouteTakeRequest) -> StreamInventory {
    if let Some(inv) = snapshot_inventory(state, &req.source.input_id) {
        return inv;
    }
    // No snapshot inventory: synthesise from the channel hint so the discrete-
    // track layout comparison can still run before the first probe.
    if let Some(channels) = req.source_channels {
        if req.source.kind == StreamKind::Audio {
            return StreamInventory::from_streams(vec![StreamDescriptor::new(
                StableStreamId::from_ts_pid(StreamKind::Audio, 0),
                StreamKind::Audio,
                "pcm",
                StreamDetail::Audio {
                    channels,
                    sample_rate: 48_000,
                },
            )])
            .with_input_id(req.source.input_id.clone());
        }
    }
    StreamInventory::new().with_input_id(req.source.input_id.clone())
}

/// Pull one input's inventory out of the conflated engine snapshot blob (the same
/// projection `routes/inputs.rs` uses), or [`None`] when absent / malformed.
fn snapshot_inventory(state: &AppState, input_id: &str) -> Option<StreamInventory> {
    let latest = state.engine.state.latest()?;
    let snapshot = latest.to_json();
    let entry = snapshot
        .get("inputs")
        .and_then(|inputs| inputs.get(input_id))
        .and_then(|input| input.get("streams"))?;
    serde_json::from_value::<StreamInventory>(entry.clone()).ok()
}

/// Build the destination's pinned-params profile from the request (the
/// classifier's TIER-2 side). The pinned audio layout / coercion / video priming
/// come from the request hints; a program bus / existing layer is the absorbing
/// Class-1 default.
fn destination_profile(req: &RouteTakeRequest) -> DestinationProfile {
    match &req.target {
        RouteTarget::VideoCell { .. } => DestinationProfile::video_cell(req.primed.unwrap_or(true)),
        RouteTarget::AudioProgramBus { .. } => DestinationProfile::audio_program_bus(),
        RouteTarget::AudioDiscreteTrack {
            pinned_channels, ..
        } => {
            // Prefer the explicit pinned-channel count on the target; fall back to
            // the absorbing program-bus-equivalent when unknown.
            let profile = match pinned_channels {
                Some(channels) => DestinationProfile::audio_discrete_track(*channels),
                None => DestinationProfile::audio_program_bus(),
            };
            if req.coerce {
                profile.coerce_to_pinned()
            } else {
                profile
            }
        }
        // A subtitle layer take always addresses an existing layer here (a new
        // track set would be a CRUD create, not a take).
        RouteTarget::SubtitleLayer { .. } => DestinationProfile::subtitle_layer(true),
    }
}

/// The destination id a crosspoint addresses (for BOLA / audit).
fn destination_id(target: &RouteTarget) -> &str {
    match target {
        RouteTarget::VideoCell { cell } => cell,
        RouteTarget::AudioProgramBus { channel } => channel,
        RouteTarget::AudioDiscreteTrack { track, .. } => track,
        RouteTarget::SubtitleLayer { layer } => layer,
    }
}

/// The three crosspoint kinds a `/routing/{kind}/take` path addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrosspointKind {
    Video,
    Audio,
    Subtitle,
}

impl CrosspointKind {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "video" => Some(Self::Video),
            "audio" => Some(Self::Audio),
            "subtitle" => Some(Self::Subtitle),
            _ => None,
        }
    }

    fn of_target(target: &RouteTarget) -> Self {
        match target {
            RouteTarget::VideoCell { .. } => Self::Video,
            RouteTarget::AudioProgramBus { .. } | RouteTarget::AudioDiscreteTrack { .. } => {
                Self::Audio
            }
            RouteTarget::SubtitleLayer { .. } => Self::Subtitle,
        }
    }
}

/// One output's routing row in `GET /api/v1/routing` (ADR-0108 §6.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OutputRouteState {
    /// The output's API id (the id `/api/v1/outputs/{id}` addresses).
    pub output: String,
    /// The video feed ON AIR: the engine's live bus when it reports one for
    /// this output, else the configured feed. `{"bus": "program"}`,
    /// `{"source": "vt1"}`, or `{"redacted": true}` when the caller may not
    /// read the feed.
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub video: serde_json::Value,
    /// The configured (persisted) video feed, redacted by the same rule. It
    /// differs from `video` after a refused start-up take or a fallback: the
    /// operator's intent is kept, Program is on air.
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub configured_video: serde_json::Value,
    /// The configured audio feed (`"follow"` unless set).
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub audio: serde_json::Value,
    /// What the audio carries now (from the on-air feed): `"program"` (the program mix),
    /// `{"source": id}`, `"preview_source"`, `"none"` (silence),
    /// `{"tracks": [name]}`, or `{"redacted": true}`. From the engine's live
    /// readback when it reports one, else resolved from the configured feed.
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub effective_audio: serde_json::Value,
    /// Whether the ON-AIR feed follows the switcher (`program`) or is direct
    /// (`source`) or the preview bus — the tally distinction (§8).
    pub tally: OutputTally,
    /// `configured` until the engine reports readback for this output, then
    /// `on_air` / `pending` / `degraded` (`redacted` with a hidden feed).
    pub state: String,
    /// The tick the current feed went on air (engine readback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_tick: Option<u64>,
    /// A take held by the fresh gate (engine readback).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingRoute>,
    /// Why a mix-minus return output is silent although its audio names a
    /// feed (`effective_audio` is then `"none"`): `{"reason": "excluded",
    /// "source": id}` (the routed source is one its return leaves out;
    /// `{"reason": "excluded", "redacted": true}` when the caller may not
    /// read that source) or `{"reason": "no_return"}` (its return bus is
    /// missing). Absent otherwise (#1070).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub audio_silenced: Option<serde_json::Value>,
}

/// A take in progress on one output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PendingRoute {
    /// The destination feed (the current feed for an audio-only take), or
    /// `{"redacted": true}`.
    #[cfg_attr(feature = "openapi", schema(value_type = Object))]
    pub video: serde_json::Value,
    /// The audio feed the pending take carries, when it carries one
    /// (`"follow"`, `"program"`, `"none"`, `{"source": id}`,
    /// `{"tracks": [name]}`, or `{"redacted": true}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<Object>))]
    pub audio: Option<serde_json::Value>,
    /// Ticks the take has been held.
    pub held_ticks: u64,
}

/// Encoder bus totals (engine readback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RoutingBuses {
    /// Video encoders running.
    pub encoders: usize,
    /// Clock ticks the routed-picture thread could not take.
    pub dropped_ticks: u64,
    /// `"N of M in use"` — whole-system principals only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_sessions: Option<String>,
    /// Passthrough (P0) counters (#344 D2b) — whole-system principals only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passthrough: Option<crate::output_routing::PassthroughTotals>,
}

/// How an output's feed relates to the switcher (ADR-0108 §8 tally).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum OutputTally {
    /// On Program: follows the switcher.
    Program,
    /// On the Preview bus.
    Preview,
    /// On the Clean bus.
    Clean,
    /// A source directly: ignores the switcher.
    Direct,
    /// Hidden from this caller.
    Redacted,
}

/// The `GET /api/v1/routing` body (ADR-0108 §6.2), filtered per object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RoutingState {
    /// One row per output the caller may read.
    pub outputs: Vec<OutputRouteState>,
    /// Encoder totals, when the engine reports readback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buses: Option<RoutingBuses>,
}

/// `OpenAPI` shape of a `POST /routing/plan` body: a crosspoint request or an
/// output request, selected by `target.kind` (`output` selects the latter).
#[cfg(feature = "openapi")]
pub struct RoutingPlanRequestDoc;

#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for RoutingPlanRequestDoc {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{OneOfBuilder, Ref};
        OneOfBuilder::new()
            .item(Ref::from_schema_name("RouteTakeRequest"))
            .item(Ref::from_schema_name("OutputRouteRequest"))
            .description(Some(
                "A crosspoint plan, or an output plan when `target.kind` is `output`.",
            ))
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for RoutingPlanRequestDoc {}

/// `OpenAPI` shape of a `POST /routing/plan` `200`: a crosspoint
/// [`RoutePlan`], or an `OutputPlan` for a `target.kind = output` request.
#[cfg(feature = "openapi")]
pub struct RoutingPlanResponseDoc;

#[cfg(feature = "openapi")]
impl utoipa::PartialSchema for RoutingPlanResponseDoc {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{OneOfBuilder, Ref};
        OneOfBuilder::new()
            .item(Ref::from_schema_name("RoutePlan"))
            .item(Ref::from_schema_name("OutputPlan"))
            .description(Some(
                "A crosspoint `RoutePlan`, or an `OutputPlan` when the request's `target.kind` is `output`.",
            ))
            .into()
    }
}

#[cfg(feature = "openapi")]
impl utoipa::ToSchema for RoutingPlanResponseDoc {}

/// `GET /api/v1/routing` — the output routing state (role: read; outputs the
/// caller may not read are omitted; feeds it may not read are redacted).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/routing",
        tag = "routing",
        responses(
            (status = 200, description = "The routing state, filtered per object.", body = RoutingState),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not authorized to read.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn get_routing(
    State(state): State<AppState>,
    principal: Principal,
) -> ControlResult<Response> {
    principal.role.require(Action::Read)?;
    let config: multiview_config::MultiviewConfig =
        serde_json::from_value(crate::boot_model::current_desired_config(&state)?)
            .map_err(|e| ControlError::Repository(format!("desired configuration: {e}")))?;
    // Each row's API id is the output RESOURCE's own id, paired with its own
    // body — exactly the source `list_outputs` / `get_output` serve — never a
    // positional zip of two differently ordered lists (BOLA: the filter must
    // authorize the id the caller would address).
    let resources = crate::boot_model::accepted_resources(&state, "outputs")?
        .map_or_else(|| state.outputs.list(), Ok)?;
    let feeds = config.output_feeds();
    let layouts = layout_sources(&state)?;
    let live = state
        .output_routing
        .as_ref()
        .and_then(|control| control.routing.snapshot());
    let mut outputs = Vec::with_capacity(resources.len());
    for versioned in resources {
        let id = versioned.resource.id;
        // The same two-axis rule the take uses (object + output axis).
        if super::output_routing::authorize_output_end(&principal, &id).is_err() {
            continue;
        }
        let body: multiview_config::Output = serde_json::from_value(versioned.resource.body)
            .map_err(|e| ControlError::Repository(format!("output {id:?} body: {e}")))?;
        let config_id = body.id();
        let feed = feeds
            .iter()
            .find(|xp| xp.output == config_id)
            .cloned()
            .unwrap_or_else(|| {
                multiview_config::OutputCrosspoint::program(
                    config_id.clone(),
                    multiview_config::MAIN_PROGRAM,
                )
            });
        let live_output = live.as_ref().and_then(|l| l.outputs.get(&config_id));
        let mut row = on_air_route_state(&principal, &layouts, &feed, live_output, id);
        if let Some(live) = live.as_ref() {
            apply_live(&principal, &layouts, &mut row, live.outputs.get(&config_id));
        }
        redact_track_inputs(&principal, &config, &mut row);
        outputs.push(row);
    }
    let buses = live.as_ref().map(|live| RoutingBuses {
        encoders: live.encoders,
        dropped_ticks: live.dropped_ticks,
        encoder_sessions: principal.is_global().then(|| {
            super::output_routing::encoder_sessions_text(live.sessions_in_use, live.sessions_max)
        }),
        passthrough: principal.is_global().then_some(live.passthrough),
    });
    Ok((StatusCode::OK, Json(RoutingState { outputs, buses })).into_response())
}

/// The output API id whose body carries config id `config_id` (the reverse
/// of the take's mapping), for events about outputs no take named.
pub(crate) fn api_id_of(state: &AppState, config_id: &str) -> Option<String> {
    let resources = crate::boot_model::accepted_resources(state, "outputs")
        .ok()?
        .map_or_else(|| state.outputs.list(), Ok)
        .ok()?;
    resources.into_iter().find_map(|versioned| {
        let body: multiview_config::Output =
            serde_json::from_value(versioned.resource.body).ok()?;
        (body.id() == config_id).then_some(versioned.resource.id)
    })
}

/// The row for `feed` (the configured crosspoint) when `live` (the engine's
/// readback for this output) says what is on air: `video`, `tally` and
/// `effective_audio` come from the LIVE bus, `configured_video` from the
/// configured feed — each redacted by its own per-object rule (#329). A live
/// bus without an ownership proof must not borrow the configured view.
fn on_air_route_state(
    principal: &Principal,
    layouts: &LayoutSources,
    feed: &multiview_config::OutputCrosspoint,
    live: Option<&crate::output_routing::OutputLive>,
    output: String,
) -> OutputRouteState {
    let Some(live) = live else {
        return output_route_state(principal, layouts, feed, output);
    };
    let mut row = output_route_state(principal, layouts, feed, output);
    let Some(on_air) = live
        .current_feed()
        .filter(|f| may_read_live(principal, layouts, f, live.cells.layout.as_ref()))
    else {
        row.video = serde_json::json!({"redacted":true});
        row.effective_audio = row.video.clone();
        row.tally = OutputTally::Redacted;
        return row;
    };
    let mut live_xp = feed.clone();
    live_xp.video = Some(on_air.video_feed());
    let configured = row.configured_video;
    row = output_route_state(principal, layouts, &live_xp, row.output);
    if let crate::output_routing::RoutedFeed::Cell(binding) = on_air {
        if feed.audio.is_follow() {
            row.effective_audio = serde_json::json!({"source": binding.input});
        }
    }
    // `configured_video`: the persisted feed, by `may_read_feed(configured)`
    // alone — never derived from the live row, so neither field's
    // readability can hide or disclose the other.
    row.configured_video = configured;
    row
}

/// Fold the engine readback into a row, redacting per the row's own rules:
/// a pending feed the caller may not read becomes `{"redacted": true}`.
fn apply_live(
    principal: &Principal,
    layouts: &LayoutSources,
    row: &mut OutputRouteState,
    live: Option<&crate::output_routing::OutputLive>,
) {
    let Some(live) = live else {
        return;
    };
    let redacted = serde_json::json!({ "redacted": true });
    if row.tally == OutputTally::Redacted {
        // The current feed is hidden: so is when it started and its health.
        "redacted".clone_into(&mut row.state);
    } else {
        let state = if live.degraded {
            "degraded"
        } else if live.pending.is_some() {
            "pending"
        } else {
            "on_air"
        };
        state.clone_into(&mut row.state);
        row.since_tick = Some(live.since_tick);
    }
    row.pending = live.pending.as_ref().map(|(_, held)| {
        let video = live
            .pending_feed()
            .filter(|feed| {
                may_read_live(principal, layouts, feed, live.cells.pending_layout.as_ref())
            })
            .map(|feed| feed.video_feed())
            .and_then(|feed| serde_json::to_value(feed).ok())
            .unwrap_or_else(|| redacted.clone());
        PendingRoute {
            video,
            audio: live.pending_audio.as_deref().map(|label| {
                audio_of_label(label)
                    .filter(|feed| may_read_audio(principal, feed))
                    .and_then(|feed| serde_json::to_value(feed).ok())
                    .unwrap_or_else(|| redacted.clone())
            }),
            held_ticks: *held,
        }
    });
    // What the output carries now, from the engine (a hidden video feed keeps
    // its effective audio hidden: `follow` would disclose it).
    if row.tally != OutputTally::Redacted {
        if let Some(label) = live.audio.as_deref() {
            row.effective_audio = effective_audio_of_label(principal, label);
        }
        if let Some(reason) = live.audio_silenced.as_deref() {
            row.effective_audio = serde_json::json!("none");
            row.audio_silenced = Some(silenced_view(principal, reason));
        }
    }
}

/// The `audio_silenced` value of an engine reason (`excluded:<id>`,
/// `no_return`), the source id shown only to a caller who may read it.
fn silenced_view(principal: &Principal, reason: &str) -> serde_json::Value {
    match reason.strip_prefix("excluded:") {
        Some(id) if crate::auth::authorize_object(principal, id).is_ok() => {
            serde_json::json!({"reason": "excluded", "source": id})
        }
        Some(_) => serde_json::json!({"reason": "excluded", "redacted": true}),
        None => serde_json::json!({"reason": reason}),
    }
}

/// A `{"tracks": [..]}` value carries each track's route input audio
/// (§6.3): one the caller may not read redacts the whole value, the same
/// rule the take's authorization applies.
fn redact_track_inputs(
    principal: &Principal,
    config: &multiview_config::MultiviewConfig,
    row: &mut OutputRouteState,
) {
    let readable = |value: &serde_json::Value| track_inputs_readable(principal, config, value);
    let redacted = serde_json::json!({ "redacted": true });
    if !readable(&row.audio) {
        row.audio = redacted.clone();
    }
    if !readable(&row.effective_audio) {
        row.effective_audio = redacted.clone();
    }
    if let Some(audio) = row.pending.as_mut().and_then(|p| p.audio.as_mut()) {
        if !readable(audio) {
            *audio = redacted;
        }
    }
}

/// An engine choice label (`follow`, `program`, `none`, `src:<id>`,
/// `track:<name>`) as the config audio feed (`None` for `preview` or an
/// unknown label).
fn audio_of_label(label: &str) -> Option<multiview_config::AudioFeed> {
    use multiview_config::AudioFeed;
    match label {
        "follow" => Some(AudioFeed::Follow),
        "program" => Some(AudioFeed::Program),
        "none" => Some(AudioFeed::None),
        _ => label
            .strip_prefix("src:")
            .map(|id| AudioFeed::Source(id.to_owned()))
            .or_else(|| {
                label
                    .strip_prefix("track:")
                    .map(|name| AudioFeed::Tracks(vec![name.to_owned()]))
            }),
    }
}

/// The `effective_audio` value of an engine carried-audio label, redacted
/// per [`may_read_audio`] (the PVW source's audio needs the Program scope).
fn effective_audio_of_label(principal: &Principal, label: &str) -> serde_json::Value {
    let redacted = serde_json::json!({ "redacted": true });
    if label == "preview" {
        return if program_scope(principal) {
            serde_json::json!("preview_source")
        } else {
            redacted
        };
    }
    audio_of_label(label)
        .filter(|feed| may_read_audio(principal, feed))
        .and_then(|feed| serde_json::to_value(feed).ok())
        .unwrap_or(redacted)
}

/// Whether `principal` may read `feed` (ADR-0108 §6.3): Read on a source; the
/// Program scope for a switcher bus. Authorization of the feed end is the same
/// rule the take uses, so readback never discloses what a take would refuse.
fn program_scope(principal: &Principal) -> bool {
    crate::auth::authorize_scope(
        principal,
        multiview_events::AuthzScope::Program(multiview_config::MAIN_PROGRAM),
    )
    .is_ok()
}

/// The accepted audio feed of `config_id`'s crosspoint as `GET /routing`
/// shows it (#342 review M3): the feed (default `follow`), or
/// `{"redacted": true}` when the caller may not read it.
pub(crate) fn audio_feed_view(
    principal: &Principal,
    config: &multiview_config::MultiviewConfig,
    feeds: &[multiview_config::OutputCrosspoint],
    config_id: &str,
) -> serde_json::Value {
    let redacted = serde_json::json!({ "redacted": true });
    let audio = feeds
        .iter()
        .find(|xp| xp.output == config_id)
        .map_or(multiview_config::AudioFeed::Follow, |xp| xp.audio.clone());
    if !may_read_audio(principal, &audio) {
        return redacted;
    }
    let value = serde_json::to_value(&audio).unwrap_or_else(|_| redacted.clone());
    // The same route-input rule `GET /routing` applies to a track feed
    // (#342 review M6), so both endpoints redact identically.
    if track_inputs_readable(principal, config, &value) {
        value
    } else {
        redacted
    }
}

/// Whether every track of a `{"tracks": [..]}` audio value has a route input
/// the caller may read (§6.3: a track carries its route input's audio); any
/// other value is readable here (its own rule is [`may_read_audio`]). The one
/// rule behind `GET /routing`'s and `GET /patch`'s track redaction.
fn track_inputs_readable(
    principal: &Principal,
    config: &multiview_config::MultiviewConfig,
    value: &serde_json::Value,
) -> bool {
    let Some(tracks) = value.get("tracks").and_then(serde_json::Value::as_array) else {
        return true;
    };
    tracks
        .iter()
        .filter_map(serde_json::Value::as_str)
        .all(|track| {
            super::output_routing::track_input(config, track)
                .is_none_or(|input| crate::auth::authorize_object(principal, &input).is_ok())
        })
}

/// Whether `principal` may read an audio feed: Read on a named source, the
/// Program scope for the mix and `follow` of a bus, per-track ids as objects.
fn may_read_audio(principal: &Principal, feed: &multiview_config::AudioFeed) -> bool {
    use multiview_config::AudioFeed;
    match feed {
        AudioFeed::Follow | AudioFeed::None => true,
        AudioFeed::Program => program_scope(principal),
        AudioFeed::Source(id) => crate::auth::authorize_object(principal, id).is_ok(),
        AudioFeed::Tracks(tracks) => tracks
            .iter()
            .all(|track| crate::auth::authorize_object(principal, track).is_ok()),
        _ => false,
    }
}

/// The sources each stored layout's cells bind, by layout id (§6.3: a layout
/// feed is readable only with Read on the layout AND on every source its
/// cells bind). Built once per readback from the accepted library; a layout
/// missing here (unknown, or a body that does not parse) is unreadable.
pub(crate) type LayoutSources = std::collections::HashMap<String, LayoutReadback>;

/// One stored layout as the readback needs it.
#[derive(Debug, Clone, Default)]
pub(crate) struct LayoutReadback {
    cells: std::collections::HashMap<String, String>,
    /// Every source its cells bind.
    pub(crate) sources: Vec<String>,
    /// Its `audio` attribute (what `follow` resolves to on it, §5.1).
    pub(crate) audio: multiview_config::LayoutAudio,
}

impl LayoutReadback {
    /// A single closure rule for full-library and scoped live readbacks.
    pub(super) fn from_body(body: &serde_json::Value) -> Option<Self> {
        let doc = multiview_config::LayoutDocument::from_body(body).ok()?;
        let cells: std::collections::HashMap<_, _> = doc
            .binding_index()
            .ok()?
            .into_iter()
            .filter_map(|(cell, input)| Some((cell.to_owned(), input?.to_owned())))
            .collect();
        Some(Self {
            sources: cells.values().cloned().collect(),
            cells,
            audio: doc.audio,
        })
    }

    fn readable(&self, readable: impl Fn(&str) -> bool) -> bool {
        self.sources.iter().all(|s| readable(s))
            && !matches!(&self.audio, multiview_config::LayoutAudio::Source(id) if !self.sources.contains(id))
    }
}

impl From<Vec<String>> for LayoutReadback {
    fn from(sources: Vec<String>) -> Self {
        Self {
            sources,
            cells: std::collections::HashMap::new(),
            audio: multiview_config::LayoutAudio::default(),
        }
    }
}

/// The sources a stored layout body binds; `None` when the body does not
/// parse as a layout document.
pub(crate) fn layout_cell_sources(body: &serde_json::Value) -> Option<Vec<String>> {
    LayoutReadback::from_body(body).map(|r| r.sources)
}

/// [`LayoutSources`] for the accepted layouts library.
pub(crate) fn layout_sources(state: &AppState) -> ControlResult<LayoutSources> {
    let layouts = match crate::routes::authoritative_layouts(state)? {
        Some(desired) => desired
            .layouts
            .iter()
            .map(|l| (l.id.clone(), l.body.clone()))
            .collect::<Vec<_>>(),
        None => crate::repository::Repository::list_layouts(state.repository.as_ref())?
            .into_iter()
            .map(|v| (v.layout.id, v.layout.body))
            .collect(),
    };
    Ok(layouts
        .into_iter()
        .filter_map(|(id, body)| Some((id, LayoutReadback::from_body(&body)?)))
        .collect())
}

pub(super) fn may_read_live(
    principal: &Principal,
    layouts: &LayoutSources,
    feed: &crate::output_routing::RoutedFeed,
    landed: Option<&crate::output_routing::LayoutBody>,
) -> bool {
    if let crate::output_routing::RoutedFeed::Layout(id) = feed {
        // The library can advance before the encoder switches. Its closure
        // is necessary but not sufficient for object-scoped callers.
        if let Some(body) = landed {
            let readable = |id: &str| crate::auth::authorize_object(principal, id).is_ok();
            if body.0.id != *id
                || body.0.revision == 0
                || !body
                    .0
                    .layout
                    .cells
                    .iter()
                    .filter_map(|cell| cell.source.as_deref())
                    .all(readable)
                || matches!(&body.0.audio,multiview_config::LayoutAudio::Source(source) if !readable(source))
            {
                return false;
            }
        } else if principal.scoped_object_ids.is_some() {
            return false;
        }
    }
    if let crate::output_routing::RoutedFeed::Cell(binding) = feed {
        if crate::auth::authorize_object(principal, &binding.input).is_err() {
            return false;
        }
    }
    may_read_feed(principal, layouts, &feed.video_feed())
}

pub(crate) fn may_read_feed(
    principal: &Principal,
    layouts: &LayoutSources,
    feed: &multiview_config::VideoFeed,
) -> bool {
    use multiview_config::VideoFeed;
    let readable = |id: &str| crate::auth::authorize_object(principal, id).is_ok();
    match feed {
        VideoFeed::Bus(_) => program_scope(principal),
        VideoFeed::Source(id) => readable(id),
        VideoFeed::Cell(address) => {
            readable(&address.layout)
                && layouts.get(&address.layout).is_some_and(|layout| {
                    layout.cells.contains_key(&address.cell) && layout.readable(readable)
                })
        }
        VideoFeed::Layout(id) => {
            readable(id)
                && layouts
                    .get(id)
                    .is_some_and(|layout| layout.readable(readable))
        }
        _ => false,
    }
}

fn output_route_state(
    principal: &Principal,
    layouts: &LayoutSources,
    feed: &multiview_config::OutputCrosspoint,
    output: String,
) -> OutputRouteState {
    use multiview_config::{FollowAudio, OutputBus, VideoFeed};
    let redacted = serde_json::json!({ "redacted": true });
    let video = feed.effective_video();
    // Every field is redacted by its own per-object rule: the audio feed can
    // name a source the caller may not read even when the video is readable.
    let audio = if may_read_audio(principal, &feed.audio) {
        serde_json::to_value(&feed.audio).unwrap_or_else(|_| redacted.clone())
    } else {
        redacted.clone()
    };
    if !may_read_feed(principal, layouts, &video) {
        return OutputRouteState {
            output,
            video: redacted.clone(),
            configured_video: redacted.clone(),
            audio,
            effective_audio: redacted,
            tally: OutputTally::Redacted,
            state: "configured".to_owned(),
            since_tick: None,
            pending: None,
            audio_silenced: None,
        };
    }
    let tally = match &video {
        VideoFeed::Bus(OutputBus::Preview) => OutputTally::Preview,
        VideoFeed::Bus(OutputBus::Clean) => OutputTally::Clean,
        VideoFeed::Bus(_) => OutputTally::Program,
        _ => OutputTally::Direct,
    };
    // `follow` of a readable video feed resolves to audio of that same feed
    // (its own source, the PVW source or the mix), so it discloses nothing
    // beyond what the readable video already shows.
    // An explicit audio feed is what the output carries (already redacted
    // per its own rule above).
    let effective_audio = if feed.audio.is_follow() {
        match FollowAudio::of(&video) {
            FollowAudio::Source(id) => serde_json::json!({ "source": id }),
            FollowAudio::Cell(address) => layouts
                .get(&address.layout)
                .and_then(|l| l.cells.get(&address.cell))
                .map_or_else(
                    || redacted.clone(),
                    |input| serde_json::json!({"source":input}),
                ),
            FollowAudio::PreviewSource => serde_json::json!("preview_source"),
            // A layout's `audio` attribute; its source is a bound cell's,
            // which `may_read_feed` already required Read on.
            FollowAudio::LayoutDefault => match &video {
                VideoFeed::Layout(id) => match layouts.get(id).map(|l| &l.audio) {
                    Some(multiview_config::LayoutAudio::None) => serde_json::json!("none"),
                    Some(multiview_config::LayoutAudio::Source(source)) => {
                        serde_json::json!({ "source": source })
                    }
                    _ => serde_json::json!("program"),
                },
                _ => serde_json::json!("program"),
            },
            _ => serde_json::json!("program"),
        }
    } else {
        audio.clone()
    };
    let video = serde_json::to_value(&video).unwrap_or_else(|_| redacted.clone());
    OutputRouteState {
        output,
        configured_video: video.clone(),
        video,
        audio,
        effective_audio,
        tally,
        state: "configured".to_owned(),
        since_tick: None,
        pending: None,
        audio_silenced: None,
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::LayoutSources;
    use super::{on_air_route_state, output_route_state, OutputTally};
    use crate::auth::{Principal, Role};
    use multiview_config::{AudioFeed, OutputCrosspoint, VideoFeed};

    fn scoped(objects: &[&str]) -> Principal {
        Principal {
            key_id: "k".into(),
            role: Role::Operator,
            scoped_object_ids: Some(objects.iter().map(|s| (*s).to_owned()).collect()),
            scoped_output_ids: None,
            scoped_discovery_domains: None,
        }
    }

    /// A key on output `o` with the Program scope (and the M/E), and the
    /// extra objects `objects`.
    fn program_scoped(objects: &[&str]) -> Principal {
        let mut all = vec!["o", "me1"];
        all.extend_from_slice(objects);
        Principal {
            scoped_output_ids: Some(vec!["program:main".into(), "o".into()]),
            ..scoped(&all)
        }
    }

    fn live(bus: &str) -> crate::output_routing::OutputLive {
        crate::output_routing::OutputLive {
            cells: crate::output_routing::CellOwners::default(),
            bus: bus.to_owned(),
            since_tick: 1,
            pending: None,
            degraded: false,
            audio: None,
            pending_audio: None,
            private_audio: false,
            audio_outgoing: Vec::new(),
            audio_silenced: None,
        }
    }

    #[test]
    fn same_address_different_owners_are_authorized_separately() {
        use crate::output_routing::{CellBinding, CellOwners};
        let address = std::sync::Arc::new(multiview_config::CellFeed {
            layout: "wall".into(),
            cell: "left".into(),
        });
        let owner = |id: &str| CellBinding {
            address: address.clone(),
            input: id.into(),
            revision: 5,
        };
        let mut current = live(&address.picture_bus());
        current.pending = Some((address.picture_bus(), 2));
        current.cells = CellOwners {
            pending_layout: None,
            layout: None,
            current: Some(owner("private")),
            pending: Some(owner("bars")),
        };
        let mut feed = OutputCrosspoint::program("o", "main");
        feed.video = Some(VideoFeed::Cell((*address).clone()));
        let layouts = LayoutSources::from([(
            "wall".into(),
            super::LayoutReadback {
                cells: std::collections::HashMap::from([("left".into(), "bars".into())]),
                sources: vec!["bars".into()],
                audio: multiview_config::LayoutAudio::None,
            },
        )]);
        let read = |ids: &[&str]| {
            let p = scoped(ids);
            let mut row = on_air_route_state(&p, &layouts, &feed, Some(&current), "o".into());
            super::apply_live(&p, &layouts, &mut row, Some(&current));
            row
        };
        let hidden = read(&["o", "wall", "bars"]);
        assert_eq!(hidden.tally, OutputTally::Redacted);
        assert_eq!(
            hidden.pending.unwrap().video,
            serde_json::json!({"cell":address.as_ref()})
        );
        let all = read(&["o", "wall", "bars", "private"]);
        assert_eq!(all.effective_audio, serde_json::json!({"source":"private"}));
        assert_eq!(all.video, all.configured_video);
        let partial = read(&["o", "wall", "private"]);
        assert_eq!(partial.tally, OutputTally::Redacted);
        assert_eq!(
            partial.pending.unwrap().video,
            serde_json::json!({"redacted":true})
        );
    }

    /// #1070 follow-up: a return output the engine reports as silenced reads
    /// `effective_audio: "none"` (never the excluded `src:<id>` it names)
    /// with the reason; the excluded source's id only for a caller who may
    /// read it.
    #[test]
    fn a_silenced_return_says_none_and_why() {
        let mut feed = OutputCrosspoint::program("ret", "main");
        feed.video = Some(VideoFeed::Source("bars".into()));
        feed.audio = AudioFeed::Source("phone".into());
        let mut current = live("src:bars");
        current.audio = Some("src:phone".into());
        current.audio_silenced = Some("excluded:phone".into());
        let layouts = LayoutSources::new();
        let read = |current: &crate::output_routing::OutputLive, ids: &[&str]| {
            let p = scoped(ids);
            let mut row = on_air_route_state(&p, &layouts, &feed, Some(current), "ret".into());
            super::apply_live(&p, &layouts, &mut row, Some(current));
            row
        };
        let row = read(&current, &["ret", "bars", "phone"]);
        assert_eq!(row.effective_audio, serde_json::json!("none"));
        assert_eq!(
            row.audio_silenced,
            Some(serde_json::json!({"reason": "excluded", "source": "phone"}))
        );
        let row = read(&current, &["ret", "bars"]);
        assert_eq!(row.effective_audio, serde_json::json!("none"));
        assert_eq!(
            row.audio_silenced,
            Some(serde_json::json!({"reason": "excluded", "redacted": true}))
        );
        current.audio = Some("program".into());
        current.audio_silenced = Some("no_return".into());
        let row = read(&current, &["ret", "bars"]);
        assert_eq!(row.effective_audio, serde_json::json!("none"));
        assert_eq!(
            row.audio_silenced,
            Some(serde_json::json!({"reason": "no_return"}))
        );
        current.audio_silenced = None;
        assert_eq!(read(&current, &["ret", "bars"]).audio_silenced, None);
    }

    #[test]
    fn unresolved_live_cell_never_borrows_the_configured_tally_or_audio() {
        let mut feed = OutputCrosspoint::program("o", "main");
        feed.video = Some(VideoFeed::Source("bars".into()));
        let current = live("cell:4:wallleft");
        let p = scoped(&["o", "bars", "wall"]);
        let layouts = LayoutSources::new();
        let mut row = on_air_route_state(&p, &layouts, &feed, Some(&current), "o".into());
        super::apply_live(&p, &layouts, &mut row, Some(&current));
        assert_eq!(row.tally, OutputTally::Redacted);
        assert_eq!(row.effective_audio, serde_json::json!({"redacted":true}));
        assert_eq!(row.since_tick, None);
        assert_eq!(row.configured_video, serde_json::json!({"source":"bars"}));
    }

    /// PR #352 review (HIGH, abuse): `video` (the live bus) and
    /// `configured_video` (the persisted feed) are redacted independently.
    #[test]
    fn live_and_configured_video_are_redacted_independently() {
        let redacted = serde_json::json!({ "redacted": true });
        let mut feed = OutputCrosspoint::program("o", "main");
        feed.video = Some(VideoFeed::Source("secret-cam".into()));
        // Live bus readable (Program scope), persisted source not.
        let row = on_air_route_state(
            &program_scoped(&[]),
            &LayoutSources::new(),
            &feed,
            Some(&live("program")),
            "o".into(),
        );
        assert_eq!(row.video, serde_json::json!({ "bus": "program" }));
        assert_eq!(row.configured_video, redacted);
        assert_eq!(row.tally, OutputTally::Program);
        let json = serde_json::to_string(&row).unwrap_or_default();
        assert!(!json.contains("secret"), "{json}");
        // The reverse: persisted source readable, live source not.
        feed.video = Some(VideoFeed::Source("bars".into()));
        let row = on_air_route_state(
            &scoped(&["o", "bars"]),
            &LayoutSources::new(),
            &feed,
            Some(&live("src:secret-cam")),
            "o".into(),
        );
        assert_eq!(row.video, redacted);
        assert_eq!(
            row.configured_video,
            serde_json::json!({ "source": "bars" })
        );
        assert_eq!(row.tally, OutputTally::Redacted);
        assert_eq!(row.effective_audio, redacted, "follow of a hidden bus");
        let json = serde_json::to_string(&row).unwrap_or_default();
        assert!(!json.contains("secret"), "{json}");
        // Neither readable: both redacted; both readable: both shown.
        feed.video = Some(VideoFeed::Source("secret-mic".into()));
        let row = on_air_route_state(
            &scoped(&["o"]),
            &LayoutSources::new(),
            &feed,
            Some(&live("src:secret-cam")),
            "o".into(),
        );
        assert_eq!(
            (row.video.clone(), row.configured_video.clone()),
            (redacted.clone(), redacted)
        );
        let row = on_air_route_state(
            &scoped(&["o", "secret-mic", "secret-cam"]),
            &LayoutSources::new(),
            &feed,
            Some(&live("src:secret-cam")),
            "o".into(),
        );
        assert_eq!(row.video, serde_json::json!({ "source": "secret-cam" }));
        assert_eq!(
            row.configured_video,
            serde_json::json!({ "source": "secret-mic" })
        );
        assert_eq!(row.tally, OutputTally::Direct);
    }

    #[test]
    fn no_unreadable_id_survives_in_any_field() {
        let mut feed = OutputCrosspoint::program("o", "main");
        feed.video = Some(VideoFeed::Source("secret-cam".into()));
        feed.audio = AudioFeed::Source("secret-mic".into());
        let row = output_route_state(&scoped(&["o"]), &LayoutSources::new(), &feed, "o".into());
        let json = serde_json::to_string(&row).unwrap_or_default();
        assert!(!json.contains("secret"), "{json}");
        assert_eq!(row.tally, OutputTally::Redacted);
        // Readable video, unreadable audio source: only the audio is redacted.
        let row = output_route_state(
            &scoped(&["o", "secret-cam"]),
            &LayoutSources::new(),
            &feed,
            "o".into(),
        );
        let json = serde_json::to_string(&row).unwrap_or_default();
        assert!(!json.contains("secret-mic"), "{json}");
        assert!(json.contains("secret-cam"), "{json}");
    }

    /// #368 review (lens 2): a layout feed is readable only with Read on the
    /// layout AND every source its cells bind; an unknown layout is hidden.
    #[test]
    fn a_layout_feed_is_redacted_unless_every_bound_source_is_readable() {
        let mut layouts = LayoutSources::new();
        layouts.insert("L".into(), vec!["bars".into(), "secret-cam".into()].into());
        let mut feed = OutputCrosspoint::program("o", "main");
        feed.video = Some(VideoFeed::Layout("L".into()));
        let row = output_route_state(&scoped(&["o", "L", "bars"]), &layouts, &feed, "o".into());
        assert_eq!(row.tally, OutputTally::Redacted);
        let json = serde_json::to_string(&row).unwrap_or_default();
        assert!(!json.contains("\"L\""), "{json}");
        let row = output_route_state(
            &scoped(&["o", "L", "bars", "secret-cam"]),
            &layouts,
            &feed,
            "o".into(),
        );
        assert_eq!(row.video, serde_json::json!({ "layout": "L" }));
        // A layout the library does not know is never shown.
        feed.video = Some(VideoFeed::Layout("Gone".into()));
        let row = output_route_state(&scoped(&["o", "Gone"]), &layouts, &feed, "o".into());
        assert_eq!(row.tally, OutputTally::Redacted);
    }

    #[test]
    fn a_stale_layout_audio_binding_is_not_an_authorized_cell_tap() {
        let mut feed = OutputCrosspoint::program("o", "main");
        feed.video = Some(VideoFeed::Layout("L".into()));
        let mut layouts = LayoutSources::new();
        layouts.insert(
            "L".into(),
            super::LayoutReadback {
                cells: std::collections::HashMap::new(),
                sources: vec!["bars".into()],
                audio: multiview_config::LayoutAudio::Source("private".into()),
            },
        );
        let row = output_route_state(&scoped(&["o", "L", "bars"]), &layouts, &feed, "o".into());
        assert_eq!(row.effective_audio, serde_json::json!({"redacted": true}));
        assert_eq!(row.tally, OutputTally::Redacted);
    }

    /// PR 2 (#306): `follow` on a layout feed resolves to the layout's
    /// `audio` attribute in the configured readback.
    #[test]
    fn follow_on_a_layout_feed_reports_its_audio_attribute() {
        let mut feed = OutputCrosspoint::program("o", "main");
        feed.video = Some(VideoFeed::Layout("L".into()));
        let who = scoped(&["o", "L", "bars"]);
        for (audio, expected) in [
            (
                multiview_config::LayoutAudio::Program,
                serde_json::json!("program"),
            ),
            (
                multiview_config::LayoutAudio::None,
                serde_json::json!("none"),
            ),
            (
                multiview_config::LayoutAudio::Source("bars".into()),
                serde_json::json!({ "source": "bars" }),
            ),
        ] {
            let mut layouts = LayoutSources::new();
            layouts.insert(
                "L".into(),
                super::LayoutReadback {
                    cells: std::collections::HashMap::new(),
                    sources: vec!["bars".into()],
                    audio,
                },
            );
            let row = output_route_state(&who, &layouts, &feed, "o".into());
            assert_eq!(row.effective_audio, expected);
        }
    }
}
