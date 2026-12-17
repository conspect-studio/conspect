//! Temporary pre-encode returns. Resolve API aliases only after both axes
//! and the stored layout closure have been authorized.
use super::output_routing::{
    authorize_layout_feed, authorize_layout_sources, authorize_output_end, config_id_of,
    read_layout, source_exists,
};
use crate::auth::{authorize_object, Action, Principal};
use crate::concurrency::IdempotencyKey;
use crate::error::{ControlError, ControlResult};
use crate::output_routing::return_leases::{Reservation, ReturnStatus};
use crate::output_routing::{FormattedVideo, ReturnOffer, ReturnRequest};
use crate::state::AppState;
use axum::{
    extract::Path,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use axum::{extract::State, Json};
use multiview_config::{LayoutAudio, LayoutDocument};

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub(crate) struct ReturnPatch {
    /// Output API ID carrying the direct input.
    upstream: String,
    /// Direct source ID, not a mixer or layout alias.
    source: String,
    /// Output API ID exclusively carrying the wall.
    destination: String,
    layout: String,
    cell: String,
    /// Positive delay in output ticks.
    delay: u16,
    /// Requested lifetime in output ticks, including priming.
    duration: u32,
}

#[derive(serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub(crate) struct ReturnPlan {
    /// Whether this caller and engine support submission of this plan.
    submission_enabled: bool,
    /// Class 1: hot wall update, not a controlled engine reset.
    change_class: u8,
    /// Opaque review of the requested selection, resolved wall and cost.
    /// This neither reserves history nor grants authority to take.
    review: String,
    /// Observed encoder input, not a downstream delivery confirmation.
    sample: FormattedVideo,
    /// Full NV12 payload before sharing. No capacity is reserved.
    history_bytes: usize,
    /// Exclusive upper bound for this observation.
    end_tick: u64,
}

fn unavailable() -> ControlError {
    ControlError::Validation("formatted return unavailable for this selection".into())
}

// A fresh secret per process prevents offline probing of config identifiers
// (which may contain private output paths). No moving worker counters, sample
// ticks or library read sequence numbers: advancing the clock isn't an edit.
fn review(
    r: &ReturnPatch,
    ids: (&str, &str),
    stored: &serde_json::Value,
    offer: &dyn ReturnOffer,
) -> ControlResult<String> {
    use hmac::{Hmac, KeyInit, Mac};
    use std::fmt::Write as _;
    static SALT: std::sync::LazyLock<uuid::Uuid> = std::sync::LazyLock::new(uuid::Uuid::new_v4);
    let wall = &offer.wall().0;
    let indices: std::collections::BTreeMap<_, _> = wall.cell_indices.iter().collect();
    let sample = offer.sample();
    let bytes = serde_json::to_vec(&(
        r,
        ids,
        offer.landing(),
        stored,
        wall.revision,
        indices,
        &wall.layout,
        &wall.audio,
        &wall.overlays,
        &wall.slates,
        &wall.sampling,
        sample.width,
        sample.height,
        offer.bytes(),
    ))
    .map_err(|_| unavailable())?;
    let mut mac =
        Hmac::<sha2::Sha256>::new_from_slice(SALT.as_bytes()).map_err(|_| unavailable())?;
    mac.update(&bytes);
    let mut proof = String::with_capacity(64);
    for byte in mac.finalize().into_bytes() {
        write!(&mut proof, "{byte:02x}").map_err(|_| unavailable())?;
    }
    Ok(proof)
}

async fn prepare(
    state: &AppState,
    p: &Principal,
    r: &ReturnPatch,
) -> ControlResult<(Box<dyn ReturnOffer>, String)> {
    p.role.require(Action::Write)?;
    p.role.require(Action::Read)?;
    authorize_output_end(p, &r.upstream)?;
    authorize_output_end(p, &r.destination)?;
    authorize_object(p, &r.source)?;
    authorize_object(p, &r.layout)?;
    let read = read_layout(state, &r.layout).await?;
    authorize_layout_feed(p, &r.layout, Some(&read))?;
    let stored = read.body.as_ref().ok_or_else(unavailable)?;
    let doc = LayoutDocument::from_body(stored).map_err(|_| unavailable())?;
    if r.delay == 0
        || r.duration <= u32::from(r.delay) + 1
        || r.upstream == r.destination
        || r.source.starts_with("bus:")
        || r.source.starts_with("layout:")
        || !source_exists(state, &r.source)?
        || !doc.routed_feedback.is_empty()
        || doc
            .binding_index()
            .map_err(|_| unavailable())?
            .get(r.cell.as_str())
            != Some(&None)
    {
        return Err(unavailable());
    }
    let request = ReturnRequest {
        upstream: config_id_of(state, &r.upstream)?.ok_or_else(unavailable)?,
        destination: config_id_of(state, &r.destination)?.ok_or_else(unavailable)?,
        source: r.source.clone(),
        layout: r.layout.clone(),
        cell: r.cell.clone(),
        delay: r.delay,
        duration: r.duration,
    };
    let ids = (request.upstream.clone(), request.destination.clone());
    let offer = state
        .output_routing
        .as_ref()
        .and_then(|control| control.routing.plan_return(request))
        .ok_or_else(unavailable)?;
    let wall = &offer.wall().0;
    authorize_layout_sources(p, &wall.layout)?;
    if let LayoutAudio::Source(id) = &wall.audio {
        authorize_object(p, id)?;
    }
    if wall.id != r.layout
        || wall.revision == 0
        || wall.feedback.is_some()
        || wall
            .cell_indices
            .get(&r.cell)
            .and_then(|i| wall.layout.cells.get(*i))
            .is_none_or(|cell| cell.source.is_some())
    {
        return Err(unavailable());
    }
    let proof = review(r, (&ids.0, &ids.1), stored, offer.as_ref())?;
    Ok((offer, proof))
}

/// Inspect a delayed video-only return into an empty routed wall cell. No take or reservation.
#[cfg_attr(feature="openapi",utoipa::path(post,path="/api/v1/buses/returns/plan",operation_id="plan_formatted_return",tag="patch",request_body=ReturnPatch,responses(
    (status=200,description="Observed pre-encode input and detached history cost",body=ReturnPlan),
    (status=403,description="Missing output or transitive source grant",body=crate::problem::Problem),
    (status=422,description="Unavailable return or incompatible wall",body=crate::problem::Problem)
)))]
pub(crate) async fn plan(
    State(state): State<AppState>,
    p: Principal,
    Json(r): Json<ReturnPatch>,
) -> ControlResult<Json<ReturnPlan>> {
    let (offer, review) = prepare(&state, &p, &r).await?;
    Ok(Json(ReturnPlan {
        submission_enabled: p.is_global() && offer.submission_enabled(),
        change_class: 1,
        review,
        sample: offer.sample(),
        history_bytes: offer.bytes(),
        end_tick: offer.end(),
    }))
}

fn operator(p: &Principal) -> ControlResult<()> {
    p.role.require(Action::Write)?;
    p.role.require(Action::Read)?;
    if !p.is_global() {
        return Err(ControlError::Forbidden(
            "temporary returns require an unrestricted operator".into(),
        ));
    }
    Ok(())
}

/// Submit a reviewed hot return. An acceptance is queued, not delivery.
#[cfg_attr(feature="openapi",utoipa::path(post,path="/api/v1/buses/returns",operation_id="apply_formatted_return",tag="patch",request_body=ReturnPatch,
    params(("If-Match"=String,Header,description="Quoted review from the plan"),("Idempotency-Key"=String,Header,description="Unique submission key; retries retained five minutes after release")),responses(
    (status=202,description="Queued or replayed operation",body=ReturnStatus),
    (status=403,description="Requires unrestricted operator",body=crate::problem::Problem),
    (status=409,description="Conflicting retry",body=crate::problem::Problem),
    (status=412,description="Plan changed",body=crate::problem::Problem),
    (status=422,description="Unavailable selection, disabled or missing key",body=crate::problem::Problem),
    (status=428,description="Missing review",body=crate::problem::Problem),
    (status=429,description="Output take rate limit",body=crate::problem::Problem),
    (status=503,description="Lease or engine capacity",body=crate::problem::Problem)
)))]
pub(crate) async fn apply(
    State(state): State<AppState>,
    p: Principal,
    IdempotencyKey(key): IdempotencyKey,
    headers: HeaderMap,
    Json(r): Json<ReturnPatch>,
) -> ControlResult<Response> {
    use sha2::{Digest, Sha256};
    operator(&p)?;
    let epoch = state
        .api_keys
        .epoch_for(&p)
        .ok_or(ControlError::Unauthenticated)?;
    let key = key.ok_or_else(|| ControlError::Validation("Idempotency-Key required".into()))?;
    let mut tags = headers.get_all("if-match").iter();
    let tag = tags
        .next()
        .ok_or(ControlError::PreconditionRequired { kind: "return" })?;
    let expected = tag
        .to_str()
        .ok()
        .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'))
        .filter(|s| {
            tags.next().is_none() && s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .ok_or_else(|| ControlError::Validation("expected one quoted return review".into()))?;
    let control = state.output_routing.as_ref().ok_or_else(unavailable)?;
    let request = serde_json::to_vec(&(&r, expected)).map_err(|_| unavailable())?;
    let permit = match control.returns.reserve(
        &p.key_id,
        Sha256::digest(key).into(),
        Sha256::digest(request).into(),
        epoch.clone(),
    )? {
        Reservation::Replay(s) => return Ok((StatusCode::ACCEPTED, Json(s)).into_response()),
        Reservation::New(permit) => permit,
    };
    let (offer, proof) = prepare(&state, &p, &r).await?;
    if proof != expected {
        return Err(ControlError::VersionConflict {
            kind: "return",
            id: r.destination,
            expected: "reviewed selection".into(),
            actual: "selection changed; plan again".into(),
        });
    }
    if !offer.submission_enabled() {
        return Err(unavailable());
    }
    let control = control.clone();
    // Transfer the permit as well as the offer: losing the HTTP connection
    // during allocation must not orphan a queued take or enable a duplicate.
    tokio::task::spawn_blocking(move || {
        use crate::output_routing::{SetChargeGuard, TakeLimiter};
        // A saturated blocking pool may outlive the service-time evidence.
        if !offer.submission_enabled() {
            return Err(unavailable());
        }
        // Only the engine enqueue consumes a take. Keep the guard in this
        // job so a disconnected HTTP handler cannot refund a live command.
        let charge = match TakeLimiter::admit_across(
            &[(&control.limiter, &[r.destination])],
            &p.key_id,
            std::time::Instant::now(),
        ) {
            Ok(charge) => SetChargeGuard::new(charge),
            Err(retry) => return Ok(super::output_routing::too_many(retry)),
        };
        let lease = offer.enqueue(epoch).ok_or(ControlError::EngineBusy)?;
        charge.commit();
        let result = permit.commit(lease)?;
        Ok((StatusCode::ACCEPTED, Json(result)).into_response())
    })
    .await
    .map_err(|_| ControlError::EngineBusy)?
}

fn operation(
    state: &AppState,
    p: &Principal,
    id: String,
    release: bool,
) -> ControlResult<Json<ReturnStatus>> {
    operator(p)?;
    state
        .api_keys
        .epoch_for(p)
        .ok_or(ControlError::Unauthenticated)?;
    state
        .output_routing
        .as_ref()
        .and_then(|c| c.returns.status(&p.key_id, &id, release))
        .map(Json)
        .ok_or(ControlError::NotFound { kind: "return", id })
}

/// Read a temporary return submitted by this key.
#[cfg_attr(feature="openapi",utoipa::path(get,path="/api/v1/buses/returns/{id}",operation_id="formatted_return_status",tag="patch",params(("id"=String,Path)),responses(
    (status=200,description="Current operation",body=ReturnStatus),
    (status=403,description="Requires unrestricted operator",body=crate::problem::Problem),
    (status=404,description="No such operation for this key",body=crate::problem::Problem)
)))]
pub(crate) async fn status(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ControlResult<Json<ReturnStatus>> {
    operation(&state, &p, id, false)
}

/// Release the lease. Previous encoded pictures and in-flight packets are not flushed.
#[cfg_attr(feature="openapi",utoipa::path(delete,path="/api/v1/buses/returns/{id}",operation_id="cancel_formatted_return",tag="patch",params(("id"=String,Path)),responses(
    (status=200,description="Released operation",body=ReturnStatus),
    (status=403,description="Requires unrestricted operator",body=crate::problem::Problem),
    (status=404,description="No such operation for this key",body=crate::problem::Problem)
)))]
pub(crate) async fn cancel(
    State(state): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ControlResult<Json<ReturnStatus>> {
    operation(&state, &p, id, true)
}
