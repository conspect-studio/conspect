//! Temporary pre-encode returns. Resolve API aliases only after both axes
//! and the stored layout closure have been authorized.
use super::output_routing::{
    authorize_layout_feed, authorize_layout_sources, authorize_output_end, config_id_of,
    read_layout, source_exists,
};
use crate::auth::{authorize_object, Action, Principal};
use crate::error::{ControlError, ControlResult};
use crate::output_routing::{FormattedVideo, ReturnOffer, ReturnRequest};
use crate::state::AppState;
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
#[cfg_attr(feature="openapi",utoipa::path(post,path="/api/v1/buses/returns/plan",tag="patch",request_body=ReturnPatch,responses(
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
        change_class: 1,
        review,
        sample: offer.sample(),
        history_bytes: offer.bytes(),
        end_tick: offer.end(),
    }))
}
