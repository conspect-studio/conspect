//! The HTTP handlers and router assembly under `/api/v1`.
//!
//! One resource is wired end to end here — **layouts** — over the
//! [`Repository`](crate::repository::Repository) trait, with `ETag`/`If-Match`
//! optimistic concurrency on every mutation (ADR-W006). The operational
//! commands (`start`/`stop`/`swap`) submit to the engine command bus and return
//! `202 Accepted` + an operation id; their outcome arrives later on the realtime
//! stream (ADR-W008). Errors are RFC 9457 problem documents.
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::audit::AuditAction;
use crate::auth::{Action, Principal};
use crate::command::{Command, OperationId};
use crate::concurrency::{IdempotencyKey, IfMatch, Reservation, Version};
use crate::error::{ControlError, ControlResult};
use crate::problem::Problem;
use crate::repository::{Layout, LayoutInput, VersionedLayout, LAYOUT_KIND};
use crate::state::AppState;

pub mod account;
pub mod account_sessions;
pub mod alarms;
pub mod audio;
pub mod audit;
pub mod cast_public;
pub mod cast_sessions;
pub mod cast_streams;
pub(crate) mod catalogue;
pub mod cloudflare;
pub mod config;
pub mod connected_apps;
pub mod devices;
pub mod discovery;
pub mod fabric;
pub(crate) mod fill_refresh;
pub mod graphics;
pub mod health;
pub mod inputs;
pub mod iptv;
pub mod licence;
pub mod logs;
pub mod media_players;
pub mod mesh;
pub mod moq;
#[cfg(feature = "moq-transport")]
pub mod moq_publish;
pub mod output_routing;
pub mod outputs;
pub mod overlays;
pub mod patch;
/// Output slots in the patch panel (#342 B2).
pub(crate) mod patch_output;
pub mod patch_set;
pub(crate) mod patch_subtitle;
pub mod preview;
pub mod probes;
pub mod registered_apps;
pub(crate) mod returns;
pub mod routing;
pub mod salvos;
pub mod source_events;
pub mod sources;
pub mod support;
pub mod switcher;
pub mod switcher_keyers;
pub mod sync_groups;
pub mod system;
pub mod tally;
pub mod telemetry;
pub mod vision;
pub mod weather;
pub(crate) mod web_capture;
pub mod whep_output;
pub mod whip;

/// A `202 Accepted` body returned for an asynchronously-applied command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AcceptedBody {
    /// The operation id correlating this command's eventual outcome on the
    /// realtime stream.
    pub operation_id: String,
    /// The command kind (e.g. `start`).
    pub kind: String,
    /// For `apply-layout` (ADR-W019): the per-cell property classes the live
    /// apply genuinely applies at the next frame boundary (e.g. `geometry`,
    /// `bindings`, `z_order`, `opacity`, `on_loss`). Absent on other commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_live: Option<Vec<String>>,
    /// For `apply-layout` (ADR-W019): the property classes that are **carried**
    /// in the stored document (persisted, exported) but not yet rendered by the
    /// compositor (e.g. `border`, `qos`, `fit`). Absent on other commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carried_only: Option<Vec<String>>,
}

/// The per-cell property classes a stored-layout live apply **genuinely
/// applies** at the frame boundary (ADR-W019): the solved geometry (grid/rect),
/// source bindings, z-order, per-cell opacity, and the per-cell `on_loss`
/// failover slate the compositor drive composites for down tiles.
const APPLY_LIVE_CLASSES: &[&str] = &["geometry", "bindings", "z_order", "opacity", "on_loss"];

/// The property classes a stored layout **carries** (persisted, exported,
/// mirrored into the working config) but the compositor does not yet render —
/// honestly reported on the `202` so the operator knows what changed on screen
/// (ADR-W019; the canvas axes are pinned for the session, ADR-R004).
const APPLY_CARRIED_CLASSES: &[&str] = &[
    "fit",
    "align",
    "border",
    "qos",
    "corner_radius",
    "scaler",
    "visible",
    "static_friendly",
    "label",
    "rotation",
    "canvas_pixel_format",
    "canvas_background",
    "canvas_color",
];

/// The body of a `POST /commands/swap` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SwapRequest {
    /// The tile/cell id whose source binding changes.
    pub tile: String,
    /// The new source/input id to bind.
    pub source: String,
}

/// The body of a `POST /commands/apply-layout` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApplyLayoutRequest {
    /// The layout id to make active on the running multiview.
    pub layout: String,
    /// Optional: take the layout to this output instead of the Program canvas
    /// (#307). A thin alias for `POST /api/v1/routing/output/take` with
    /// `{"layout": <layout>}` as the video feed: the same authorization (Write
    /// on the output and its output scope, Read on the layout and every source
    /// it shows), Idempotency-Key contract, limits and response. Allowed with
    /// or without a switcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<ApplyLayoutTarget>,
}

/// Where `apply-layout` sends the layout when `target` is present (#307).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ApplyLayoutTarget {
    /// The output API id (the id `/api/v1/outputs/{id}` addresses).
    pub output: String,
}

/// Whether the accepted configuration declares a switcher M/E: then the
/// Program canvas is the M/E bus, `apply-layout` cannot replace it, and cell
/// edits are refused (#307). Reads the accepted envelope (else the adopted
/// config) under a boot model, else the loaded base document — the section
/// the composed document carries verbatim — without composing or validating
/// the whole document, so a store-only run with no working layout still
/// answers.
pub(crate) fn switcher_declared(state: &AppState) -> ControlResult<bool> {
    if let Some(model) = &state.boot_model {
        let declared = |config: &multiview_config::MultiviewConfig| {
            config
                .switcher
                .as_ref()
                .is_some_and(|switcher| !switcher.mix_effects.is_empty())
        };
        return Ok(match model.accepted().map_err(ControlError::Repository)? {
            Some(desired) => declared(&desired.config),
            None => declared(&model.adopted_config()),
        });
    }
    Ok(state
        .base_document
        .as_deref()
        .and_then(|document| document.get("switcher"))
        .and_then(|switcher| switcher.get("mix_effects"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|mix_effects| !mix_effects.is_empty()))
}

/// Attach the resource's `ETag` to a successful response carrying a layout.
fn layout_response(status: StatusCode, versioned: &VersionedLayout) -> Response {
    let etag = versioned.version.to_etag();
    let mut response = (status, Json(versioned.layout.clone())).into_response();
    if let Ok(value) = header::HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response
}

/// Read the accepted layout library, not its replaceable SQLite projection.
/// Review R3-03: the in-memory accepted snapshot, not a fresh
/// `desired.json` read-parse-validate on every layout list/GET.
pub(crate) fn authoritative_layouts(
    state: &AppState,
) -> ControlResult<Option<std::sync::Arc<crate::boot_model::DesiredState>>> {
    let Some(model) = &state.boot_model else {
        return Ok(None);
    };
    model.accepted().map_err(ControlError::Repository)
}

/// Return a layout with the envelope-owned version. Older envelopes without
/// explicit counters use version one until their next accepted mutation.
pub(crate) fn authoritative_layout(
    desired: &crate::boot_model::DesiredState,
    id: &str,
) -> ControlResult<VersionedLayout> {
    let layout = desired
        .layouts
        .iter()
        .find(|layout| layout.id == id)
        .cloned()
        .ok_or_else(|| ControlError::NotFound {
            kind: LAYOUT_KIND,
            id: id.to_owned(),
        })?;
    Ok(VersionedLayout {
        version: Version::new(desired.layout_versions.get(id).copied().unwrap_or(1)),
        layout,
    })
}

/// `GET /api/v1/layouts` — list all layouts (role: read).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/layouts",
        tag = "layouts",
        responses(
            (status = 200, description = "All layouts, id-sorted.", body = [Layout]),
            (status = 401, description = "Missing or invalid credentials.", body = Problem),
            (status = 403, description = "Authenticated but not authorized to read.", body = Problem),
        ),
    )
)]
async fn list_layouts(
    State(state): State<AppState>,
    principal: Principal,
) -> ControlResult<Json<Vec<Layout>>> {
    principal.role.require(Action::Read)?;
    // Per-object ROW visibility (BOLA, ADR-W005/ADR-W025): a layout is gated by
    // its OWN id (`get_layout` 403s an out-of-scope id), so the list must drop
    // rows outside the allowlist — exactly as `list_devices` does. A layout
    // carries no embedded device_ref, so the row filter alone is complete; it is
    // a no-op for an unscoped principal.
    let mut layouts = if let Some(desired) = authoritative_layouts(&state)? {
        desired.layouts.clone()
    } else {
        state
            .repository
            .list_layouts()?
            .into_iter()
            .map(|v| v.layout)
            .collect()
    };
    layouts.retain(|layout| crate::auth::authorize_object(&principal, &layout.id).is_ok());
    layouts.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Json(layouts))
}

/// `GET /api/v1/layouts/{id}` — fetch one layout (role: read; per-object authz).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/layouts/{id}",
        tag = "layouts",
        params(("id" = String, Path, description = "Layout id.")),
        responses(
            (status = 200, description = "The layout (ETag in the response header).", body = Layout),
            (status = 401, description = "Missing or invalid credentials.", body = Problem),
            (status = 403, description = "Not authorized to read this layout.", body = Problem),
            (status = 404, description = "No layout with that id.", body = Problem),
        ),
    )
)]
async fn get_layout(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> ControlResult<Response> {
    principal.role.require(Action::Read)?;
    crate::auth::authorize_object(&principal, &id)?;
    let versioned = if let Some(desired) = authoritative_layouts(&state)? {
        authoritative_layout(&desired, &id)?
    } else {
        state.repository.get_layout(&id)?
    };
    Ok(layout_response(StatusCode::OK, &versioned))
}

/// `POST /api/v1/layouts/{id}` — create a layout (role: write; per-object authz).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/layouts/{id}",
        tag = "layouts",
        params(("id" = String, Path, description = "Layout id.")),
        request_body = LayoutInput,
        responses(
            (status = 201, description = "The created layout (ETag in the response header).", body = Layout),
            (status = 401, description = "Missing or invalid credentials.", body = Problem),
            (status = 403, description = "Not authorized to write.", body = Problem),
        ),
    )
)]
async fn create_layout(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
    Json(input): Json<LayoutInput>,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    crate::auth::authorize_object(&principal, &id)?;
    let _mutation = state.lock_config_mutation().await;
    create_layout_locked(&state, &principal, id, input).await
}

fn validate_feedback(id: &str, body: &serde_json::Value) -> ControlResult<usize> {
    if body.get("routed_feedback").is_some() {
        let doc = multiview_config::LayoutDocument::from_body(body)
            .map_err(|e| ControlError::Validation(e.to_string()))?;
        doc.solve_named(id)
            .map_err(|e| ControlError::Validation(e.to_string()))?;
        return doc
            .feedback_plan()
            .map(|plan| plan.map_or(0, |plan| plan.bytes))
            .map_err(|e| ControlError::Validation(e.to_string()));
    }
    Ok(0)
}

async fn create_layout_locked(
    state: &AppState,
    principal: &Principal,
    id: String,
    input: LayoutInput,
) -> ControlResult<Response> {
    validate_feedback(&id, &input.body)?;
    if state.boot_model.is_none() {
        let versioned = state.repository.create_layout(&id, input)?;
        state.audit(
            &principal.key_id,
            AuditAction::Create,
            LAYOUT_KIND,
            &id,
            Some(versioned.layout.body.clone()),
        );
        return Ok(layout_response(StatusCode::CREATED, &versioned));
    }
    let mut layouts = crate::boot_model::layout_library(state)?;
    if layouts.iter().any(|layout| layout.id == id) {
        return Err(ControlError::Validation(format!(
            "layout {id:?} already exists"
        )));
    }
    layouts.push(Layout {
        id: id.clone(),
        name: input.name,
        body: input.body,
    });
    let config: multiview_config::MultiviewConfig =
        serde_json::from_value(crate::boot_model::current_desired_config(state)?)
            .map_err(|e| ControlError::Validation(format!("desired configuration: {e}")))?;
    crate::boot_model::commit_desired(state, config, layouts).await?;
    let desired = authoritative_layouts(state)?
        .ok_or_else(|| ControlError::Repository("desired envelope was not published".into()))?;
    let versioned = authoritative_layout(&desired, &id)?;
    // Audit only after the mutation succeeded (who/what/when).
    state.audit(
        &principal.key_id,
        AuditAction::Create,
        LAYOUT_KIND,
        &id,
        Some(versioned.layout.body.clone()),
    );
    Ok(layout_response(StatusCode::CREATED, &versioned))
}

/// The #307 guard of [`update_layout`] for a layout `registered` as an M/E
/// source (from its [`crate::me_layouts::LayoutFence`]): `Ok(true)` when the
/// edit is allowed, `Ok(false)` when it is not registered.
fn authorize_me_layout_edit(
    state: &AppState,
    principal: &Principal,
    id: &str,
    body: &serde_json::Value,
    registered: bool,
) -> ControlResult<bool> {
    if !registered {
        return Ok(false);
    }
    let forbidden = || {
        ControlError::Forbidden(
            "routed-layout: this layout is an M/E source; changing it needs the Program scope, \
             the M/E and Read on every source it shows"
                .to_owned(),
        )
    };
    let allowed =
        crate::auth::authorize_scope(principal, multiview_events::AuthzScope::Program("main"))
            .is_ok()
            && crate::auth::authorize_object(principal, "me1").is_ok()
            && multiview_config::LayoutDocument::from_body(body).is_ok_and(|document| {
                document
                    .cells
                    .iter()
                    .filter_map(|cell| cell.source.input_id.as_deref())
                    .all(|source| crate::auth::authorize_object(principal, source).is_ok())
            });
    if !allowed {
        return Err(forbidden());
    }
    output_routing::resolve_me_layout_body(state, id, body)
        .map_err(ControlError::LayoutNotAdmissible)?;
    Ok(true)
}

/// `PUT /api/v1/layouts/{id}` — replace a layout (role: write; If-Match → 412).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        put,
        path = "/api/v1/layouts/{id}",
        tag = "layouts",
        params(("id" = String, Path, description = "Layout id.")),
        request_body = LayoutInput,
        responses(
            (status = 200, description = "The replaced layout (new ETag in the response header). A layout registered as an M/E source (#307) swaps its body at the next tick.", body = Layout),
            (status = 401, description = "Missing or invalid credentials.", body = Problem),
            (status = 403, description = "Not authorized to write; or `routed-layout`: the layout is on air on an output, or registered as an M/E source and the caller lacks the Program scope, the M/E or Read on every source the new body shows.", body = Problem),
            (status = 404, description = "No layout with that id.", body = Problem),
            (status = 409, description = "Cannot admit the shared frame store for the routed layout. No edit was committed.", body = Problem, content_type = "application/problem+json"),
            (status = 412, description = "If-Match precondition failed.", body = Problem),
            (status = 422, description = "`layout-not-admissible`: the layout is registered as an M/E source and the new body would no longer be one (another canvas, a translucent cell, or a nested layout/bus cell); nothing was committed.", body = Problem),
        ),
    )
)]
async fn update_layout(
    State(state): State<AppState>,
    principal: Principal,
    if_match: IfMatch,
    Path(id): Path<String>,
    Json(input): Json<LayoutInput>,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    crate::auth::authorize_object(&principal, &id)?;
    // Enforce the optimistic-concurrency precondition against the live version
    // before mutating.
    let _mutation = state.lock_config_mutation().await;
    let desired = authoritative_layouts(&state)?;
    let current = if let Some(desired) = &desired {
        authoritative_layout(desired, &id)?
    } else {
        state.repository.get_layout(&id)?
    };
    if_match.require(LAYOUT_KIND, &id, current.version)?;
    update_layout_locked(&state, &principal, id, input).await
}

/// Both whole documents and typed cell patches pass the same live-output
/// authorization, M/E fence, persistence and revision notification path.
/// Caller holds the config mutation lock and checked the current `ETag`.
async fn update_layout_locked(
    state: &AppState,
    principal: &Principal,
    id: String,
    input: LayoutInput,
) -> ControlResult<Response> {
    // §6.3: an edit of a layout on air on an output needs Write on those
    // outputs and Read on every source the new body shows.
    let authorized =
        output_routing::authorize_routed_layout_edit(state, principal, &id, Some(&input.body))?;
    let history_bytes = validate_feedback(&id, &input.body)?;
    // #307 review A3/M3: fence the layout BEFORE the registration check and
    // the commit. Until the guard drops (after the commit, or on any early
    // return) no body of it is registered; afterwards only a body read after
    // the commit (an in-flight older read is refused `layout-changed`).
    let fence = state
        .me_layouts
        .as_ref()
        .map(|registry| registry.begin_edit(&id));
    // #307: an edit of a layout registered as an M/E source changes what the
    // M/E can put on air: Program scope + the M/E object + Read on every
    // source the NEW body binds (one generic 403), and the new body must
    // stay admissible (422, checked before the commit).
    let me_registered = authorize_me_layout_edit(
        state,
        principal,
        &id,
        &input.body,
        fence
            .as_ref()
            .is_some_and(crate::me_layouts::LayoutFence::registered),
    )?;
    if history_bytes > 0
        && state
            .output_routing
            .as_ref()
            .is_some_and(|control| !control.routing.history_edit_fits(&id, history_bytes))
    {
        return Err(ControlError::Conflict("Cannot admit the shared frame store for this live layout. Reduce the delay or retry after pending routes settle.".into()));
    }
    let versioned = if state.boot_model.is_some() {
        let mut layouts = crate::boot_model::layout_library(state)?;
        let layout = layouts
            .iter_mut()
            .find(|layout| layout.id == id)
            .ok_or_else(|| ControlError::NotFound {
                kind: LAYOUT_KIND,
                id: id.clone(),
            })?;
        layout.name = input.name;
        layout.body = input.body;
        let config: multiview_config::MultiviewConfig =
            serde_json::from_value(crate::boot_model::current_desired_config(state)?)
                .map_err(|e| ControlError::Validation(format!("desired configuration: {e}")))?;
        crate::boot_model::commit_desired(state, config, layouts).await?;
        let desired = authoritative_layouts(state)?
            .ok_or_else(|| ControlError::Repository("desired envelope was not published".into()))?;
        authoritative_layout(&desired, &id)?
    } else {
        state.repository.update_layout(&id, input)?
    };
    // Outputs routed to this layout follow the committed edit live.
    output_routing::notify_layout_change(state, &id, Some(&versioned.layout.body), &authorized);
    // The M/E layout source swaps its body at the next tick (its revision is
    // taken after the commit, like `notify_layout_change`).
    if let (Some(registry), true) = (state.me_layouts.as_ref(), me_registered) {
        if let Ok(body) = output_routing::resolve_me_layout_body(state, &id, &versioned.layout.body)
        {
            registry.update_body(body, state.source_demand.as_ref());
        }
    }
    // The fence completes now: its revision is taken after the commit.
    drop(fence);
    state.audit(
        &principal.key_id,
        AuditAction::Update,
        LAYOUT_KIND,
        &id,
        Some(versioned.layout.body.clone()),
    );
    Ok(layout_response(StatusCode::OK, &versioned))
}

/// `DELETE /api/v1/layouts/{id}` — delete a layout (role: administer; If-Match).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        delete,
        path = "/api/v1/layouts/{id}",
        tag = "layouts",
        params(("id" = String, Path, description = "Layout id.")),
        responses(
            (status = 204, description = "The layout was deleted."),
            (status = 401, description = "Missing or invalid credentials.", body = Problem),
            (status = 403, description = "Not authorized to administer.", body = Problem),
            (status = 404, description = "No layout with that id.", body = Problem),
            (status = 409, description = "`layout-on-air`: this layout is registered as an M/E source (#307): it is on Program, Preview or a mixer input, or was within the last 10 s; nothing changed.", body = Problem),
            (status = 412, description = "If-Match precondition failed.", body = Problem),
        ),
    )
)]
async fn delete_layout(
    State(state): State<AppState>,
    principal: Principal,
    if_match: IfMatch,
    Path(id): Path<String>,
) -> ControlResult<StatusCode> {
    principal.role.require(Action::Administer)?;
    crate::auth::authorize_object(&principal, &id)?;
    let _mutation = state.lock_config_mutation().await;
    let desired = authoritative_layouts(&state)?;
    let current = if let Some(desired) = &desired {
        authoritative_layout(desired, &id)?
    } else {
        state.repository.get_layout(&id)?
    };
    if_match.require(LAYOUT_KIND, &id, current.version)?;
    // §6.3: deleting a layout on air moves its outputs to Program, so it
    // needs Write on every output it feeds (403 `routed-layout`).
    let authorized = output_routing::authorize_routed_layout_edit(&state, &principal, &id, None)?;
    // #307 (review A3): a layout registered as an M/E source at all
    // (referenced or still lingering) cannot be deleted: 409
    // `layout-on-air`, nothing changes. Otherwise the layout is fenced
    // before the commit, so an in-flight read of it can never register the
    // deleted body afterwards.
    let fence = match state.me_layouts.as_ref().map(|r| r.begin_delete(&id)) {
        Some(Err(_)) => return Err(ControlError::LayoutOnAir(id)),
        Some(Ok(fence)) => Some(fence),
        None => None,
    };
    if state.boot_model.is_some() {
        let mut layouts = crate::boot_model::layout_library(&state)?;
        let config: multiview_config::MultiviewConfig =
            serde_json::from_value(crate::boot_model::current_desired_config(&state)?)
                .map_err(|e| ControlError::Validation(format!("desired configuration: {e}")))?;
        let selected = crate::boot_model::selected_layout_id(&state, &config, &layouts)?;
        layouts.retain(|layout| layout.id != id);
        if selected == id {
            let replacement = layouts.first().ok_or_else(|| {
                ControlError::Validation("cannot delete the last selected layout".into())
            })?;
            crate::boot_model::commit_desired_with_selection(
                &state,
                config,
                layouts.clone(),
                replacement.id.clone(),
            )
            .await?;
        } else {
            crate::boot_model::commit_desired_with_selection(&state, config, layouts, selected)
                .await?;
        }
    } else {
        state.repository.delete_layout(&id)?;
    }
    // Outputs routed to the deleted layout fall back to Program.
    output_routing::notify_layout_change(&state, &id, None, &authorized);
    drop(fence);
    state.audit(
        &principal.key_id,
        AuditAction::Delete,
        LAYOUT_KIND,
        &id,
        None,
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Submit a command, honoring the `Idempotency-Key` and returning `202`.
///
/// Shared by every operational-command handler (start/stop/swap and the salvo +
/// tally-override surfaces): it reserves the idempotency key, builds the command
/// with the minted [`OperationId`], and `try_submit`s it **non-blocking** so a
/// full bus sheds to `503` (invariant #10) rather than ever blocking the engine.
pub(crate) fn submit_accepted(
    state: &AppState,
    idem: &IdempotencyKey,
    build: impl FnOnce(OperationId) -> Command,
) -> ControlResult<Response> {
    let body = submit_accepted_body(state, idem, |op| Ok(build(op)))?;
    Ok((StatusCode::ACCEPTED, Json(body)).into_response())
}

/// [`submit_accepted`]'s core, returning the `202` body instead of a built
/// response so a handler can decorate it (e.g. `apply-layout`'s
/// `applied_live`/`carried_only` classes) before serializing.
///
/// The `build` closure runs **inside the fresh-reservation arm** and may fail
/// (e.g. `apply-layout`'s resolve+solve, ADR-W019): a replayed
/// `Idempotency-Key` therefore answers from the reservation **without**
/// re-running `build`, and a `build` refusal **releases** the reservation (the
/// command never reached the engine) so a corrected retry with the same key
/// can actually submit — exactly the shed-on-full rule.
pub(crate) fn submit_accepted_body(
    state: &AppState,
    idem: &IdempotencyKey,
    build: impl FnOnce(OperationId) -> ControlResult<Command>,
) -> ControlResult<AcceptedBody> {
    match state.idempotency.reserve(idem.0.as_deref()) {
        Reservation::Capacity => Err(ControlError::IdempotencyCapacity),
        Reservation::Replay(op) => {
            // A retried request with the same key: return the original id
            // without re-enqueuing the command (and without re-running
            // `build` — the original command already reached the engine, so
            // the honest answer to "did it land?" is this 202 even if the
            // referenced resource has since changed or been deleted).
            Ok(AcceptedBody {
                operation_id: op.to_string(),
                kind: "replay".to_owned(),
                applied_live: None,
                carried_only: None,
            })
        }
        Reservation::Fresh(op) => {
            let command = match build(op.clone()) {
                Ok(command) => command,
                Err(refusal) => {
                    // The command was never built (a pre-submit refusal, e.g.
                    // a 422): release the reservation so a corrected retry
                    // with the same key re-reserves and actually submits.
                    state.idempotency.release(idem.0.as_deref(), &op);
                    return Err(refusal);
                }
            };
            let kind = command.kind().to_owned();
            // The command-outcome correlation key (if any) — computed from the
            // command before it is submitted (and moved). Commands with a single,
            // unambiguous outcome event (start/stop, named salvo arm/take/cancel)
            // are keyed; others yield no key and ride the stream uncorrelated.
            let corr_key = crate::realtime::CorrKey::for_command(&command);
            // Non-blocking submit: a full bus sheds load (503) rather than
            // blocking the engine (invariant #10). If the submit is shed, the
            // command never reached the engine, so we MUST release the
            // idempotency reservation we just took — otherwise a client retry
            // with the same key would hit `Reservation::Replay` and receive a
            // false `202 Accepted` (kind:"replay") for a command that was never
            // enqueued. Releasing lets the retry re-reserve and actually submit.
            if let Err(_shed) = state.commands.try_submit(command) {
                state.idempotency.release(idem.0.as_deref(), &op);
                return Err(ControlError::EngineBusy);
            }
            // The command is enqueued: record its outcome correlation so the
            // realtime projection echoes this op id as `corr` on the matching
            // outcome event (ADR-W008). Recorded only on the success path, so a
            // shed command leaves no orphan correlation. The engine drains on its
            // own tick cadence (never synchronously here), and the realtime
            // projection runs on separate per-client tasks, so the correlation is
            // recorded before any outcome can be delivered. The registry is
            // bounded drop-oldest and never on the engine hot loop (invariant #10).
            if let Some(key) = corr_key {
                state.corr.record(key, op.clone());
            }
            Ok(AcceptedBody {
                operation_id: op.to_string(),
                kind,
                applied_live: None,
                carried_only: None,
            })
        }
    }
}

/// Redact embedded **managed-device id** references from a resource `body` that a
/// scoped principal is not authorized to see (BOLA visibility, ADR-W005/ADR-W025).
///
/// Some config objects carry a managed device id in a *field* rather than being a
/// device collection: a device-projected source/output via `device_ref`
/// (ADR-M009), and a sync group's `members[].device` (ADR-M010). The resource
/// itself is gated by its own id, so an in-scope principal still sees the row —
/// but an **out-of-scope device id embedded in it would leak the device's
/// existence**, exactly the enumeration a single-device `GET` would `403`. So for
/// an object-scoped principal this drops any such reference whose device is
/// outside the allowlist:
///
/// * top-level `body.device_ref` (source/output) — the key is removed.
/// * each `body.members[].device` (sync group) — the key is removed from that
///   member object (the member entry and its `offset_ms` stay; only the hidden
///   device id is dropped).
///
/// An **unscoped** principal (`scoped_object_ids: None`, the default
/// admin/operator/viewer) is a no-op — every reference is shown unchanged. This
/// is a pure read-side projection on the response body; it never mutates the
/// stored resource.
pub(crate) fn redact_out_of_scope_device_refs(
    principal: &Principal,
    resource: &mut crate::resource_store::Resource,
) {
    redact_device_refs_in_body(principal, &mut resource.body);
}

/// Redact embedded out-of-scope managed-device id references **in a body
/// [`serde_json::Value`]** for a scoped principal (BOLA visibility,
/// ADR-W005/ADR-W025) — the shape-level core of
/// [`redact_out_of_scope_device_refs`].
///
/// Operates directly on a JSON body so it serves both a wrapped
/// [`Resource`](crate::resource_store::Resource) (the live source/output/
/// sync-group reads) and a bare body value (an **audit `detail`**, which carries
/// the full resource body on an Update). Drops, when the referenced device is
/// outside the allowlist:
///
/// * top-level `device_ref` (source/output) — the key is removed.
/// * each `members[].device` (sync group) — the key is removed from that member.
///
/// An **unscoped** principal is a no-op. A `body` that is not a JSON object (or
/// carries neither key) is left unchanged.
pub(crate) fn redact_device_refs_in_body(principal: &Principal, body: &mut serde_json::Value) {
    // Unscoped principals see everything: nothing to redact (fast path).
    if !principal.is_scoped() {
        return;
    }
    let out_of_scope =
        |device_id: &str| crate::auth::authorize_object(principal, device_id).is_err();

    // Source/output device-projection link.
    if let Some(serde_json::Value::String(device_id)) = body.get("device_ref") {
        if out_of_scope(device_id) {
            if let Some(map) = body.as_object_mut() {
                map.remove("device_ref");
            }
        }
    }

    // Sync-group member device ids.
    if let Some(serde_json::Value::Array(members)) = body.get_mut("members") {
        for member in members.iter_mut() {
            let leaks = matches!(
                member.get("device"),
                Some(serde_json::Value::String(device_id)) if out_of_scope(device_id)
            );
            if leaks {
                if let Some(member_map) = member.as_object_mut() {
                    member_map.remove("device");
                }
            }
        }
    }
}

/// Deny a request that exposes or mutates a **whole-system** artifact for a
/// principal scoped on ANY authorization axis (BOLA wholesale-enumeration
/// defense, ADR-W005 / ADR-W025 / ADR-W026).
///
/// Some surfaces span the entire desired-state: the config export and the
/// support bundle embed *every* device id, `device_ref`, and sync-group member
/// id in one document, and the config mutations revert-to-start / promote
/// rewrite the *entire* running / boot document across all objects. Per-field
/// redaction cannot apply (a scope-filtered config is not a valid runnable
/// document), and a scoped operator has no business rewriting state for objects
/// outside its allowlist — so a principal restricted on the object, output, OR
/// discovery-domain axis is denied outright. Only a principal that can see the
/// whole system ([`Principal::is_global`]) is allowed; an unscoped
/// admin/operator/viewer is a no-op.
///
/// Keyed off the unified `is_global` predicate rather than a frozen per-axis
/// check, so a newly-added scope axis is covered automatically.
///
/// # Errors
///
/// [`ControlError::Forbidden`] if the principal is scoped on any axis.
pub(crate) fn require_unscoped_for_whole_system(principal: &Principal) -> Result<(), ControlError> {
    if !principal.is_global() {
        return Err(ControlError::Forbidden(format!(
            "principal {:?} is scoped (object, output, or discovery-domain) and may not \
             access a whole-system artifact (it would disclose or mutate resources outside \
             its allowlist)",
            principal.key_id
        )));
    }
    Ok(())
}

/// The exact operator/portal copy the Conspect startup gate (S1) refuses a NEW
/// program-output start with at the `block-new-instance` rung (ADR-0050 §5/§6.2).
/// **Verbatim** — the cli's `BLOCK_NEW_INSTANCE_REASON` and the portal show the
/// same words; the trailing clause is the never-off-air promise.
const BLOCK_NEW_INSTANCE_REASON: &str =
    "Lease expired — new engine instances won't start; running ones untouched";

/// `POST /api/v1/commands/start` — start program output (role: write; 202).
///
/// Gated by the Conspect startup gate (S1, ADR-0050 §5): when the entitlement
/// ladder is at the `block-new-instance` rung, a NEW start is refused with a
/// `409 lease_expired` RFC-9457 problem carrying [`BLOCK_NEW_INSTANCE_REASON`].
/// A **running** program is never touched — `stop` and every operational command
/// stay reachable; this blocks only a *new* start (the never-off-air promise).
/// The gate is a lock-free read of the entitlement store off the engine hot loop.
async fn cmd_start(
    State(state): State<AppState>,
    principal: Principal,
    idem: IdempotencyKey,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    // S1 startup gate: refuse a NEW start at the block-new-instance rung (the
    // lock fires only on positive evidence of a lapsed lease — an unlicensed /
    // compliant machine starts normally, fail-toward-leniency).
    let blocked = state
        .licence
        .store
        .status()
        .is_some_and(|status| status.blocks_new_instances);
    if blocked {
        return Ok(Problem::new(
            StatusCode::CONFLICT.as_u16(),
            "lease_expired",
            "Lease expired (new starts blocked)",
        )
        .with_detail(BLOCK_NEW_INSTANCE_REASON)
        .with_instance("/settings/licence")
        .into_response());
    }
    submit_accepted(&state, &idem, |op| Command::Start { op })
}

/// `POST /api/v1/commands/stop` — stop program output (role: write; 202).
async fn cmd_stop(
    State(state): State<AppState>,
    principal: Principal,
    idem: IdempotencyKey,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    submit_accepted(&state, &idem, |op| Command::Stop { op })
}

// Accepted intent outranks the active snapshot. A device can appear there
// without ever having been adopted. Check the real boot file too, not just
// the original Loaded snapshot. No configuration contents in the response.
fn restart_inputs_safe(path: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(boot) = multiview_config::MultiviewConfig::load_from_toml(&text) else {
        return false;
    };
    let Ok(desired) = crate::boot_model::load_desired(path) else {
        return false;
    };
    boot.validate().is_ok()
        && !boot
            .sources
            .iter()
            .chain(desired.iter().flat_map(|d| &d.config.sources))
            .any(|s| matches!(s.kind, multiview_config::SourceKind::Device { .. }))
}

/// Class 2: request a supervised, tick-boundary engine restart.
#[cfg_attr(feature="openapi", utoipa::path(
    post, path="/api/v1/commands/restart", tag="commands",
    responses(
        (status=202,description="Restart accepted; engine output will be interrupted. Reconnect after supervisor restart.",body=AcceptedBody),
        (status=401,description="Credentials required",body=Problem),
        (status=403,description="Unscoped administrator required",body=Problem),
        (status=409,description="Exit underway, capture active or new starts blocked",body=Problem),
        (status=503,description="No supervised restart capability",body=Problem)
    )
))]
pub(crate) async fn cmd_restart(
    State(state): State<AppState>,
    principal: Principal,
) -> ControlResult<Response> {
    principal.role.require(Action::Administer)?;
    require_unscoped_for_whole_system(&principal)?;
    let (Some(request), Some(model)) = (&state.live_apply.restart, &state.boot_model) else {
        return Ok(Problem::new(
            503,
            "restart_unavailable",
            "Supervised restart is unavailable",
        )
        .into_response());
    };
    if state
        .licence
        .store
        .status()
        .is_some_and(|s| s.blocks_new_instances)
    {
        return Ok(Problem::new(409, "lease_expired", BLOCK_NEW_INSTANCE_REASON).into_response());
    }
    let _mutation = state.lock_config_mutation().await;
    let path = model.boot_path().to_owned();
    if !tokio::task::spawn_blocking(move || restart_inputs_safe(&path))
        .await
        .unwrap_or(false)
    {
        return Ok(Problem::new(
            409,
            "restart_state_unavailable",
            "Check startup configuration and remove local capture devices before restarting",
        )
        .into_response());
    }
    if model
        .adopted_sources()
        .iter()
        .any(|s| matches!(s.kind, multiview_config::SourceKind::Device { .. }))
    {
        return Ok(Problem::new(
            409,
            "capture_configured",
            "Remove local capture devices before restarting",
        )
        .into_response());
    }
    if state.accepted_state_frozen() || !request() {
        return Ok(
            Problem::new(409, "engine_exiting", "Engine shutdown already in progress")
                .into_response(),
        );
    }
    state.freeze_accepted_state();
    let op = OperationId::new().to_string();
    state.audit(
        &principal.key_id,
        AuditAction::Command,
        "engine",
        "restart",
        Some(serde_json::json!({"operation_id":op})),
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(AcceptedBody {
            operation_id: op,
            kind: "restart".to_owned(),
            applied_live: None,
            carried_only: None,
        }),
    )
        .into_response())
}

/// `POST /api/v1/commands/swap` — swap a tile's source (role: write; 202).
async fn cmd_swap(
    State(state): State<AppState>,
    principal: Principal,
    idem: IdempotencyKey,
    Json(req): Json<SwapRequest>,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    crate::auth::authorize_object(&principal, &req.tile)?;
    // Per-object authz on the SOURCE too (BOLA, SEC-09): a swap binds the source
    // input onto the tile, so a scoped operator may swap in only sources within
    // its object allowlist (a missing/out-of-scope id fails closed).
    crate::auth::authorize_object(&principal, &req.source)?;
    // #307 review M1: with a switcher M/E the document's cells are neither
    // Program (the M/E bus) nor the stored layout outputs show, so a swap
    // would be a silent no-op. Refused after authorization (no existence
    // leak) and before the idempotency reservation (the key stays usable).
    if switcher_declared(&state)? {
        return Err(ControlError::SwitcherOwnsCells("a tile swap"));
    }
    let tile = req.tile.clone();
    let source = req.source.clone();
    let response = submit_accepted(&state, &idem, |op| Command::SwapSource {
        op,
        tile: req.tile,
        source: req.source,
    })?;
    // Audit the accepted command (the engine reports its outcome separately on
    // the realtime stream; what we audit here is the operator's request).
    state.audit(
        &principal.key_id,
        AuditAction::Command,
        "tile",
        &tile,
        Some(serde_json::json!({ "command": "swap", "source": source })),
    );
    Ok(response)
}

/// The accepted configuration with a stored layout's `canvas`/`layout`/`cells`
/// folded in: the state an apply of that layout would make the accepted one.
fn prospective_layout_config(
    state: &AppState,
    body: &serde_json::Value,
) -> ControlResult<multiview_config::MultiviewConfig> {
    let mut document = crate::boot_model::current_desired_config(state)?;
    let object = document
        .as_object_mut()
        .ok_or_else(|| ControlError::Repository("config base is not an object".into()))?;
    for key in ["canvas", "layout", "cells"] {
        let value = body
            .get(key)
            .ok_or_else(|| ControlError::Validation(format!("selected layout has no {key}")))?;
        merge_selected_layout_key(object, key, value);
    }
    serde_path_to_error::deserialize(document).map_err(|e| {
        ControlError::Validation(format!("selected config at `{}`: {}", e.path(), e.inner()))
    })
}

/// Fold one stored-layout key into the desired config document.
///
/// A stored layout's `canvas` carries only the geometry it authored (size and
/// rate). Fields it omits, such as `pixel_format`, `background` and `color`,
/// keep their running values instead of failing the whole apply.
fn merge_selected_layout_key(
    object: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: &serde_json::Value,
) {
    if key == "canvas" {
        if let (Some(current), Some(stored)) = (
            object
                .get_mut(key)
                .and_then(serde_json::Value::as_object_mut),
            value.as_object(),
        ) {
            for (field, field_value) in stored {
                current.insert(field.clone(), field_value.clone());
            }
            return;
        }
    }
    object.insert(key.into(), value.clone());
}

/// `POST /api/v1/commands/apply-layout` — apply a **stored** layout to the
/// running multiview, live, at the next frame boundary (role: write;
/// per-object authz; 202) — ADR-W019, invariant #11 Class-1.
///
/// The stored layout body is resolved from the layouts repository and solved
/// **here, at request time** (off the engine hot path): an unknown id, a body
/// that does not parse as a `{canvas, layout, cells}` document, one that does
/// not solve (bad grid / geometry), a pinned-canvas mismatch (a Class-2
/// change — ADR-R004), or an unknown running canvas (no seeded snapshot — the
/// gate fails closed) is an honest `422` **before** any `202`. On `202` the
/// command carries the solved layout, so the engine's frame-boundary drain
/// only swaps (O(cells), no I/O — invariants #1/#10); the `202` body's
/// `applied_live`/`carried_only` arrays state which per-cell property classes
/// genuinely apply on screen. Idempotency reserves **before** resolution: a
/// replayed `Idempotency-Key` returns the original operation id (kind
/// `replay`, undecorated) without re-resolving, and a refused resolve
/// releases the key. The submit mirrors [`cmd_swap`] (shed-on-full) and never
/// blocks the engine (invariant #10); the outcome rides the realtime stream
/// as a `job.progress` event (ADR-W008).
///
/// #307: with a switcher M/E declared the Program canvas is the M/E bus, so a
/// request without `target` answers `422 switcher-owns-program` BEFORE any
/// idempotency reservation (the key stays free). With `target: {output}` the
/// request is an output take of the layout (`take_output_as`, the same code
/// path as `POST /routing/output/take`).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/commands/apply-layout",
        tag = "commands",
        request_body = ApplyLayoutRequest,
        responses(
            (status = 202, description = "Apply-layout accepted: the stored layout was resolved + solved and will swap in at the next frame boundary; `applied_live`/`carried_only` state the property classes. Outcome on the realtime stream (`job.progress`).", body = AcceptedBody),
            (status = 401, description = "Missing or invalid credentials.", body = Problem),
            (status = 403, description = "Not authorized to apply a layout.", body = Problem),
            (status = 404, description = "With `target`: unknown output (as `POST /routing/output/take`).", body = Problem),
            (status = 409, description = "With `target`: the output take's 409s (`routing-unavailable`, `output-kind-unroutable`, `capacity`, `aux-capacity`, …).", body = Problem),
            (status = 422, description = "The layout id does not exist, its stored body does not parse/solve, its canvas differs from the running session's pinned canvas (Class-2), or the running canvas is unknown (no seeded snapshot — the gate fails closed). Without `target` while a switcher M/E is declared: type `/problems/switcher-owns-program` (the Program canvas is the M/E bus; returned before the Idempotency-Key is reserved, so nothing is reserved, persisted or sent; the detail names `POST /routing/output/take` and `POST /switcher/commands/select_preview` with `{\"layout\": id}`, a stored layout as an M/E source). With `target`: the output take's 422s.", body = Problem),
            (status = 429, description = "With `target`: over the output take rate limits; see Retry-After.", body = Problem),
            (status = 503, description = "Engine command bus at capacity; shed.", body = Problem),
        ),
    )
)]
#[allow(
    clippy::too_many_lines,
    reason = "reservation, validation and enqueue form an ordered control-plane transaction"
)]
pub(crate) async fn cmd_apply_layout(
    State(state): State<AppState>,
    principal: Principal,
    idem: IdempotencyKey,
    Json(req): Json<ApplyLayoutRequest>,
) -> ControlResult<Response> {
    if let Some(target) = &req.target {
        // The alias runs the output take's whole path, authorization first.
        let take = output_routing::OutputRouteRequest {
            target: output_routing::OutputTargetKind::Output(output_routing::OutputTarget {
                output: target.output.clone(),
                stream: output_routing::OutputStream::Video,
            }),
            feed: Some(multiview_config::VideoFeed::Layout(req.layout.clone())),
            audio: None,
        };
        return output_routing::take_output_as(&state, &principal, &idem, &take).await;
    }
    principal.role.require(Action::Write)?;
    crate::auth::authorize_object(&principal, &req.layout)?;

    let layout = req.layout.clone();
    // ADR-W024 MAJOR-B round 5: hold the config-mutation lock across
    // resolve→submit→adopt so the persister (same lock) can never compose
    // mid-apply, and the layout snapshot advances atomically with the engine
    // submit. The adopted canvas/layout/cells come from the working-layout body
    // captured here; they are adopted into the snapshot ONLY when the
    // `ApplyLayout` lands (a shed leaves the snapshot at the prior adopted
    // layout, so a shed apply-layout never leaks into `active.toml`).
    let _mutation = state.lock_config_mutation().await;
    // #307: with a switcher M/E the Program canvas is the M/E bus. Refused
    // BEFORE the idempotency reservation: nothing reserved, persisted or sent,
    // so the same key stays usable for the operation the operator meant.
    if switcher_declared(&state)? {
        return Err(ControlError::SwitcherOwnsProgram(req.layout));
    }
    // Reserve the idempotency key and a bounded engine slot before the disk
    // commit. A full bus cannot create an unacknowledged accepted selection.
    let op = match state.idempotency.reserve(idem.0.as_deref()) {
        Reservation::Capacity => return Err(ControlError::IdempotencyCapacity),
        Reservation::Replay(op) => {
            return Ok((
                StatusCode::ACCEPTED,
                Json(AcceptedBody {
                    operation_id: op.to_string(),
                    kind: "replay".into(),
                    applied_live: None,
                    carried_only: None,
                }),
            )
                .into_response());
        }
        Reservation::Fresh(op) => op,
    };
    let Ok(permit) = state.commands.try_reserve() else {
        state.idempotency.release(idem.0.as_deref(), &op);
        return Err(ControlError::EngineBusy);
    };
    // Resolve once, then persist before the reserved slot publishes its command.
    // Release the idempotency reservation on every pre-submit refusal.
    let prepared: ControlResult<_> = async {
        // An unknown stored-layout id is a 422 problem before any 202 (ADR-W019).
        let versioned = if let Some(desired) = authoritative_layouts(&state)? {
            authoritative_layout(&desired, &req.layout)
        } else {
            state.repository.get_layout(&req.layout)
        }
        .map_err(|e| match e {
            ControlError::NotFound { .. } => ControlError::Validation(format!(
                "layout {:?} does not exist in the layouts library",
                req.layout
            )),
            other => other,
        })?;
        let resolved = crate::command::resolve_layout_document(
            &req.layout,
            &versioned.layout.body,
            state.running_canvas.as_ref(),
        )?;
        // No switcher is declared here (refused above, #307), so the resulting
        // state's Program canvas is the layout itself; the commit below still
        // runs the full start-up admission (`admit_for_boot`) before persisting.
        if state.boot_model.is_some() {
            let config = prospective_layout_config(&state, &versioned.layout.body)?;
            crate::boot_model::commit_desired_with_selection(
                &state,
                config,
                crate::boot_model::layout_library(&state)?,
                req.layout.clone(),
            )
            .await?;
        }
        Ok((versioned, resolved))
    }
    .await;
    let (versioned, resolved) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            state.idempotency.release(idem.0.as_deref(), &op);
            return Err(error);
        }
    };
    let command = Command::ApplyLayout {
        op: op.clone(),
        layout: req.layout,
        document: Some(Box::new(resolved)),
    };
    let corr_key = crate::realtime::CorrKey::for_command(&command);
    state.commands.observe(&command);
    permit.send((command, None));
    if let Some(key) = corr_key {
        state.corr.record(key, op.clone());
    }
    let mut body = AcceptedBody {
        operation_id: op.to_string(),
        kind: "apply_layout".into(),
        applied_live: None,
        carried_only: None,
    };
    // A FRESH landed apply (not a replay) → adopt the layout into the snapshot
    // (MAJOR-B round 5). A shed never reaches here (`submit_accepted_body`
    // returns `Err(EngineBusy)`), so a shed apply-layout leaves the snapshot at
    // the prior adopted layout.
    if let Some(model) = state.boot_model.as_ref() {
        model.select_layout(layout.clone());
        adopt_layout_from_body(model, &versioned.layout.body);
    }
    // State honestly which per-cell property classes land on screen at the
    // frame boundary vs are carried-but-not-yet-rendered (ADR-W019). A replay
    // body stays undecorated: it answers "did the original land?", it does not
    // re-promise an apply.
    if body.kind != "replay" {
        body.applied_live = Some(APPLY_LIVE_CLASSES.iter().map(|s| (*s).to_owned()).collect());
        body.carried_only = Some(
            APPLY_CARRIED_CLASSES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        );
    }
    // Audit the accepted command (the engine reports its outcome separately on
    // the realtime stream; what we audit here is the operator's request).
    state.audit(
        &principal.key_id,
        AuditAction::Command,
        "layout",
        &layout,
        Some(serde_json::json!({ "command": "apply_layout" })),
    );
    Ok((StatusCode::ACCEPTED, Json(body)).into_response())
}

/// Adopt a landed `ApplyLayout`'s canvas/layout/cells into the boot-model
/// snapshot (ADR-W024 MAJOR-B round 5): the working-layout `body` is the
/// authored `{canvas, layout, cells}` shape. Each section is deserialized into
/// its typed form; a section that fails to deserialize (in practice impossible —
/// the body already validated on the store write) is skipped, leaving the
/// snapshot's prior adopted value rather than persisting an invalid layout.
/// Call ONLY while holding the config-mutation lock.
fn adopt_layout_from_body(model: &crate::boot_model::BootModel, body: &serde_json::Value) {
    let canvas = body
        .get("canvas")
        .and_then(|v| serde_json::from_value::<multiview_config::Canvas>(v.clone()).ok());
    let layout = body
        .get("layout")
        .and_then(|v| serde_json::from_value::<multiview_config::Layout>(v.clone()).ok());
    let cells = body
        .get("cells")
        .and_then(|v| serde_json::from_value::<Vec<multiview_config::Cell>>(v.clone()).ok());
    if let (Some(canvas), Some(layout), Some(cells)) = (canvas, layout, cells) {
        model.adopt_layout(canvas, layout, cells);
    }
}

impl axum::extract::FromRequestParts<AppState> for Principal {
    type Rejection = ControlError;

    fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        // Authentication is synchronous (no I/O), so resolve it now and hand
        // axum an already-ready future.
        std::future::ready(authenticate_principal(parts, state))
    }
}

/// Resolve the request's [`Principal`] from its headers (synchronous).
pub(crate) fn authenticate_principal(
    parts: &axum::http::request::Parts,
    state: &AppState,
) -> Result<Principal, ControlError> {
    authenticate(parts, state).map(|(principal, _)| principal)
}

/// Authenticate the request once and return the [`Principal`] together with
/// HOW it authenticated (ABUSE-3): the provenance is the branch that
/// actually succeeded, in the same step, never inferred later by verifying
/// the credential again (a key revoked in between would otherwise read as
/// "not a native key, so a JWT").
pub(crate) fn authenticate(
    parts: &axum::http::request::Parts,
    state: &AppState,
) -> Result<(Principal, crate::cast_streams::AuthOrigin), ControlError> {
    use crate::cast_streams::AuthOrigin;
    // A connected app calling through `/mcp` (#1072). The type is private to
    // this crate and request extensions cannot come from the network, so only
    // the MCP endpoint can have set it.
    if let Some(app) = parts.extensions.get::<crate::mcp::ConnectedApp>() {
        return Ok((app.principal().clone(), AuthOrigin::ConnectedApp));
    }
    // Auth disabled (explicit trusted-network mode): every request is a local
    // admin, no credential required.
    if state.auth_disabled {
        return Ok((Principal::local_admin(), AuthOrigin::LocalAdmin));
    }
    let header = header_value(&parts.headers, header::AUTHORIZATION);
    // Primary: native API key. If that fails and a JWT validator is
    // configured, fall back to OAuth2/JWT (the alternative authn path).
    match state.api_keys.verify_authorization(header.as_deref()) {
        Ok(principal) => Ok((principal, AuthOrigin::ApiKey)),
        Err(api_key_err) => state
            .authenticate_jwt(header.as_deref())
            .ok_or(api_key_err)?
            .map(|principal| (principal, AuthOrigin::Jwt)),
    }
}

/// An authenticated request: its [`Principal`] and the provenance of that
/// very authentication ([`authenticate`]; ABUSE-3). For handlers that record
/// how their caller authenticated (cast stream creation).
#[derive(Debug, Clone)]
pub(crate) struct Authenticated(pub Principal, pub crate::cast_streams::AuthOrigin);

impl axum::extract::FromRequestParts<AppState> for Authenticated {
    type Rejection = ControlError;

    fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(
            authenticate(parts, state).map(|(principal, origin)| Self(principal, origin)),
        )
    }
}

/// Extract a header value as an owned string, if present and valid UTF-8.
fn header_value(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Build the versioned-document resource CRUD routes (layouts plus the
/// config-as-code stores: sources, outputs, overlays, probes) and the
/// read-only input stream inventory. Split from [`api_router`] so each stays
/// a readable size.
#[expect(
    clippy::too_many_lines,
    reason = "one flat route table per resource family reads best as a single list"
)]
fn resource_router() -> Router<AppState> {
    Router::new()
        .route("/layouts", get(list_layouts))
        .route("/buses", get(fabric::inventory))
        .route("/buses/returns/plan", post(returns::plan))
        .route("/buses/returns", post(returns::apply))
        .route("/buses/returns/{id}", get(returns::status).delete(returns::cancel))
        .route("/layouts/{id}/instances/{instance}", post(fabric::instantiate))
        .route("/layouts/{id}/bindings", axum::routing::patch(fabric::rebind))
        .route(
            "/layouts/{id}",
            get(get_layout)
                .post(create_layout)
                .put(update_layout)
                .delete(delete_layout),
        )
        // IPTV-ORG source browser (ADR-M015): status/index/places/links/logos/probes
        // (read), probes POST (write), refresh/import (administer). All per-caller
        // scoped; control plane only.
        .route("/catalogues/iptv-org/status", get(catalogue::get_status))
        .route("/catalogues/iptv-org/index", get(catalogue::get_index))
        .route("/catalogues/iptv-org/places", get(catalogue::get_places))
        .route("/catalogues/iptv-org/links", get(catalogue::get_links))
        .route("/catalogues/iptv-org/logos/{k}", get(catalogue::get_logo))
        .route("/catalogues/iptv-org/refresh", post(catalogue::post_refresh))
        .route(
            "/catalogues/iptv-org/import",
            post(catalogue::post_import)
                .layer(axum::extract::DefaultBodyLimit::max(catalogue::IMPORT_BODY_LIMIT)),
        )
        .route("/catalogues/iptv-org/probes", post(catalogue::post_probe))
        .route("/catalogues/iptv-org/probes/{id}", get(catalogue::get_probe))
        .route(
            "/catalogues/iptv-org/sources",
            post(catalogue::post_bulk_sources),
        )
        // Sources resource CRUD (managed inputs), mirroring layouts.
        .route("/sources", get(sources::list_sources))
        .route("/sources/status", get(sources::list_source_status))
        .route("/sources/{id}/status", get(sources::get_source_status))
        .route("/sources/{id}/tally", get(crate::source_tally::stream_tally))
        .route("/sources/{id}/start", post(sources::start_source))
        .route("/sources/{id}/stop", post(sources::stop_source))
        .route("/sources/import/m3u", post(iptv::import_m3u))
        .route("/iptv", get(iptv::get_iptv).put(iptv::put_iptv))
        .route(
            "/sources/{id}",
            get(sources::get_source)
                .post(sources::create_source)
                .put(sources::update_source)
                .delete(sources::delete_source),
        )
        .route("/sources/{id}/network", post(catalogue::post_source_network))
        // Graphics (CG): data sources, templates, items, playout channels.
        .route("/graphics/data-sources", get(graphics::list_data_sources))
        .route(
            "/graphics/data-sources/{id}",
            get(graphics::get_data_source)
                .put(graphics::put_data_source)
                .delete(graphics::delete_data_source),
        )
        .route("/graphics/templates", get(graphics::list_templates))
        .route(
            "/graphics/templates/{id}/sample.jpg",
            get(graphics::template_sample),
        )
        .route("/graphics/items", get(graphics::list_items))
        .route(
            "/graphics/items/{id}",
            get(graphics::get_item)
                .put(graphics::put_item)
                .delete(graphics::delete_item),
        )
        .route(
            "/graphics/items/{id}/thumbnail.jpg",
            get(graphics::item_thumbnail),
        )
        .route("/graphics/channels", get(graphics::list_channels))
        .route("/graphics/channels/{id}", get(graphics::get_channel))
        .route(
            "/graphics/channels/{id}/rundown",
            get(graphics::get_rundown).put(graphics::put_rundown),
        )
        .route("/graphics/channels/{id}/cue", post(graphics::cue))
        .route("/graphics/channels/{id}/take", post(graphics::take))
        .route("/graphics/channels/{id}/clear", post(graphics::clear))
        .route("/graphics/channels/{id}/next", post(graphics::next))
        // BOM weather locations (management-plane poller + normalized data).
        .route("/weather/locations", get(weather::list_locations))
        .route(
            "/weather/locations/{id}",
            get(weather::get_location)
                .put(weather::put_location)
                .delete(weather::delete_location),
        )
        // Read-only input elementary-stream inventory (RT-3): every stream an
        // input offers, projected from the off-engine cached snapshot (inv #10).
        .route("/inputs/{id}/streams", get(inputs::get_input_streams))
        .route("/inputs/{id}/events", get(source_events::get_source_events))
        .route(
            "/inputs/{id}/events/journal",
            get(source_events::get_event_journal),
        )
        .route(
            "/inputs/{id}/events/journal.jsonl",
            get(source_events::get_event_journal_dump),
        )
        .route(
            "/events/journal.jsonl",
            get(source_events::get_event_journal_export),
        )
        .route(
            "/inputs/{id}/events/test",
            post(source_events::post_source_event_test),
        )
        .route(
            "/inputs/{id}/events/automation",
            get(source_events::get_automation).put(source_events::put_automation),
        )
        .route(
            "/inputs/{id}/events/automation/arm",
            post(source_events::post_automation_arm),
        )
        .route(
            "/inputs/{id}/events/automation/disarm",
            post(source_events::post_automation_disarm),
        )
        .route(
            "/inputs/{id}/events/automation/restore",
            post(source_events::post_automation_restore),
        )
        // Outputs resource CRUD (managed sinks/servers), mirroring layouts.
        .route("/outputs", get(outputs::list_outputs))
        .route(
            "/outputs/{id}",
            get(outputs::get_output)
                .post(outputs::create_output)
                .put(outputs::update_output)
                .delete(outputs::delete_output),
        )
        // Viewer playback URL derivation (ADR-0101): "a link to copy the
        // actual URL to paste into a tool like VLC".
        .route("/outputs/{id}/playback", get(outputs::get_output_playback))
        // Live push-link state (listening / connected / reconnecting / drops),
        // projected from the off-engine snapshot (inv #10).
        .route("/outputs/{id}/link", get(outputs::get_output_link))
        // The audio-routing singleton document (program-bus + discrete tracks).
        .route(
            "/audio-routing",
            get(audio::get_audio_routing).put(audio::put_audio_routing),
        )
        // Overlays resource CRUD (managed overlay layers), mirroring layouts.
        .route("/overlays", get(overlays::list_overlays))
        .route(
            "/overlays/{id}",
            get(overlays::get_overlay)
                .post(overlays::create_overlay)
                .put(overlays::update_overlay)
                .delete(overlays::delete_overlay),
        )
        // Probes resource CRUD (per-cell fail-state detection), mirroring
        // sources.
        .route("/probes", get(probes::list_probes))
        .route(
            "/probes/{id}",
            get(probes::get_probe)
                .post(probes::create_probe)
                .put(probes::update_probe)
                .delete(probes::delete_probe),
        )
        .merge(device_router())
        // The patch panel, mixer-input slice (ADR-0110 §12.8, #341).
        .merge(patch::router())
}

/// Build the managed-devices surface (ADR-M008/M009/M011/W017): the device
/// registry CRUD + status + bare-verb actions + stream-binding projections,
/// ephemeral Cast sessions, mDNS discovery, and presentation-sync groups.
/// Split from [`resource_router`] so each stays a readable size.
fn device_router() -> Router<AppState> {
    // Managed-devices CRUD (ADR-M008): the config-as-code device registry,
    // plus the read-only runtime status snapshot, the bare-verb actions
    // (ADR-W017), and the declared stream-binding projections (ADR-M009).
    Router::new()
        .route("/devices", get(devices::list_devices))
        .route(
            "/devices/{id}",
            get(devices::get_device)
                .post(devices::create_device)
                .put(devices::update_device)
                .delete(devices::delete_device),
        )
        .route("/devices/{id}/status", get(devices::get_device_status))
        .route("/devices/{id}/probe", post(devices::probe_device))
        .route("/devices/{id}/set-mode", post(devices::set_mode))
        .route(
            "/devices/{id}/set-mode/plan",
            post(devices::plan_set_mode_route),
        )
        .route("/devices/{id}/reboot", post(devices::reboot_device))
        .route("/devices/{id}/identify", post(devices::identify_device))
        .route(
            "/devices/{id}/test-pattern",
            post(devices::test_pattern),
        )
        .route(
            "/devices/{id}/source-candidates",
            get(devices::source_candidates),
        )
        .route(
            "/devices/{id}/output-targets",
            get(devices::output_targets),
        )
        // Ephemeral Cast sessions (DEV-D2, ADR-M011): start/list/stop an
        // ad-hoc cast of a served HLS rendition, save-as-device promotion,
        // and the receiver-namespace volume verb. Runtime-only — never part
        // of the devices store, never exported.
        .route(
            "/cast/sessions",
            get(cast_sessions::list_cast_sessions).post(cast_sessions::start_cast_session),
        )
        .route(
            "/cast/sessions/{id}",
            get(cast_sessions::get_cast_session).delete(cast_sessions::stop_cast_session),
        )
        .route(
            "/cast/sessions/{id}/save",
            post(cast_sessions::save_cast_session),
        )
        .route(
            "/cast/sessions/{id}/volume",
            post(cast_sessions::set_cast_volume),
        )
        // Cast stream tokens for the browser sender (ADR-0111): the cast
        // config, and token-scoped streams of one cast output each.
        .route("/cast/config", get(cast_streams::get_cast_config))
        .route(
            "/cast/streams",
            get(cast_streams::list_cast_streams).post(cast_streams::create_cast_stream),
        )
        .route(
            "/cast/streams/{id}",
            get(cast_streams::get_cast_stream).delete(cast_streams::delete_cast_stream),
        )
        // mDNS device discovery (ADR-M008 §6 / ADR-0041): kick a time-bounded
        // browse (202 + device.discovered events) and read the untrusted
        // inventory. Discovery never creates a device — confirm-adopt is the
        // separate POST /devices/{id} referencing a discovered address.
        .route(
            "/discovery/devices/scan",
            post(discovery::scan_devices),
        )
        .route("/discovery/devices", get(discovery::list_discovered))
        // Presentation-sync-groups CRUD (ADR-M008/M010) + the measure action.
        .route("/sync-groups", get(sync_groups::list_sync_groups))
        .route(
            "/sync-groups/{id}",
            get(sync_groups::get_sync_group)
                .post(sync_groups::create_sync_group)
                .put(sync_groups::update_sync_group)
                .delete(sync_groups::delete_sync_group),
        )
        .route(
            "/sync-groups/{id}/measure",
            post(sync_groups::measure_sync_group),
        )
}

/// Build the Conspect **account / licensing / telemetry** sub-router: the local
/// entitlement plane, the local mesh, the telemetry pipe (consent + schema), the
/// diagnostics snapshot, the account-side audit + pending-actions, and the local
/// support surface. Split out of [`api_router`] so each stays under the
/// `too_many_lines` lint, mirroring [`resource_router`]; all control-plane only,
/// off the engine hot loop (invariant #10).
///
/// **Two-pipe separation (ADR-0052 §1):** the licensing heartbeat-status lives
/// under `/licensing/`; the telemetry consent + schema live under `/telemetry/`.
/// They are deliberately distinct paths and are **never** co-mingled.
fn conspect_router() -> Router<AppState> {
    Router::new()
        // Local licence (Conspect, CONSPECT-1 / ADR-0050): the computed licence
        // resource (enforcement is DATA → always 200), the lease install path
        // (verify + install a presented signed binding), and the salted CBOR
        // challenge export. All-local: no licence-server calls; never off air.
        .route("/licence", get(licence::get_licence))
        .route("/licence/lease", post(licence::install_lease))
        .route("/licence/challenge", get(licence::get_challenge))
        // The read-only heartbeat-status surface (Conspect Hook 4, ADR-0050 §3):
        // the honest local heartbeat status (transport + last/next contact +
        // payload fields). The spec mandates NO mutating endpoint — `get` only.
        // This is the LICENSING pipe — under `/licensing/`, never `/telemetry/`.
        .route(
            "/licensing/heartbeat-status",
            get(licence::get_heartbeat_status),
        )
        // Local mesh (Conspect, CONSPECT-3a / ADR-0051): the always-on discovery
        // + relay status (GET, never an off switch — the spec's locked row), the
        // relay opt-in toggle (a real persisted PUT), and the untrusted
        // discovered-peer inventory (GET). Control-plane only; no engine handle
        // (invariant #10). There is intentionally NO route that disables discovery.
        .route("/mesh/status", get(mesh::get_status))
        .route("/mesh/relay", axum::routing::put(mesh::set_relay))
        .route("/mesh/peers", get(mesh::list_peers))
        // Telemetry pipe (Conspect, ADR-0052): the opt-in daily-pipe consent
        // (GET + PUT, off by default, last-writer-wins) and the published schema
        // (sent + never-sent). Deliberately under `/telemetry/`, never co-mingled
        // with the licensing heartbeat under `/licensing/` (two-pipe separation).
        // Consent gates NO local route. Control-plane only (invariant #10).
        .route(
            "/telemetry/consent",
            get(telemetry::get_consent).put(telemetry::set_consent),
        )
        .route("/telemetry/schema", get(telemetry::get_schema))
        // Diagnostics snapshot (Conspect, spec §4.2 / ADR-0053): the one-button
        // support bundle (logs + engine state, never media) — POST assembles →
        // 202 {snapshot_id}; GET reads it back by id. Composed by the shared #111
        // context-pack composer from the consent-independent local retention
        // buffer + redacted config. Control-plane only (inv #10).
        .route("/diagnostics/snapshot", post(telemetry::request_snapshot))
        .route("/diagnostics/{id}", get(telemetry::get_snapshot))
        // Account-side append-only audit (Conspect §10/§11): cursor-paginated.
        .route("/account/audit", get(account::list_account_audit))
        // Pending remote-actions strip + local cancel (local always wins).
        .route("/actions/pending", get(account::list_pending_actions))
        .route("/actions/{id}/cancel", post(account::cancel_action))
        // Local support surface (Conspect §10/§11): tier-derived entitlement
        // routing, the local ticket store (CS-xxxx, machine-context auto-attach,
        // reply/close), the previewable redacted media-free context-pack
        // composer, and local approve/deny of inbound egress data requests.
        .route("/support/entitlement", get(support::get_entitlement))
        .route(
            "/support/tickets",
            get(support::list_tickets).post(support::raise_ticket),
        )
        .route("/support/tickets/{id}", get(support::get_ticket))
        .route("/support/tickets/{id}/reply", post(support::reply_ticket))
        .route("/support/tickets/{id}/close", post(support::close_ticket))
        .route("/support/bundle", post(support::compose))
        .route("/support/bundle/{id}", get(support::get_bundle))
        .route(
            "/support/data-request/{id}/approve",
            post(support::approve_data_request),
        )
        .route(
            "/support/data-request/{id}/deny",
            post(support::deny_data_request),
        )
}

/// The health-warning routes: the read-only list (SA-0 / ADR-0035: active
/// capability mismatches, e.g. GPU present but compositing fell back to CPU,
/// with remediation) and the acknowledgement of the persisted
/// `accepted-state-rejected` warning (#324).
fn health_router() -> Router<AppState> {
    Router::new()
        .route("/health", get(health::list_health))
        .route("/health/{code}/ack", post(health::ack_health_warning))
}

/// Build the `/api/v1` resource + command routes (without the realtime or docs
/// routes, which are wired by [`crate::router()`]).
#[allow(clippy::too_many_lines)] // One `.route()` line per endpoint; splitting it loses the single at-a-glance map.
pub fn api_router() -> Router<AppState> {
    let router = Router::new();
    // `MoQ` ingest leases (docs/architecture/moq-ingest.md): their own Bearer
    // resolution (account session → Write API key → source token), so not
    // Principal-extracted. Native publishers only: no CORS.
    #[cfg(feature = "moq-transport")]
    let router = router
        .route("/sources/{id}/moq-publish", post(moq_publish::open))
        .route(
            "/sources/{id}/moq-publish/{lease_id}",
            get(moq_publish::status).delete(moq_publish::close),
        );
    router
        .route("/cloudflare/credentials", post(cloudflare::save))
        .route("/cloudflare/{action}", post(cloudflare::execute))
        .merge(resource_router())
        .merge(conspect_router())
        .route("/commands/start", post(cmd_start))
        .route("/commands/stop", post(cmd_stop))
        .route("/commands/restart", post(cmd_restart))
        .route("/commands/swap", post(cmd_swap))
        .route("/commands/apply-layout", post(cmd_apply_layout))
        .route("/alarms", get(alarms::list_alarms))
        .route("/alarms/{id}/ack", post(alarms::ack_alarm))
        // Read-only structured log tail (ADR-0060): recent buffered records from
        // the bounded drop-oldest ring, filterable by resource/kind/level/since.
        .route("/logs", get(logs::list_logs))
        .merge(health_router())
        // Read-only system capability + licence surface (ADR-W030): which
        // codec/compositor backends are available, the compositor class, the
        // effective build-profile licence, and the NDI attribution. System-global
        // (no per-object axis) — a viewer may read it.
        .route("/system/capabilities", get(system::system_capabilities))
        // Salvo operator surface: CRUD + arm/take/cancel.
        .route("/salvos", get(salvos::list_salvos))
        .route(
            "/salvos/{id}",
            get(salvos::get_salvo)
                .put(salvos::put_salvo)
                .delete(salvos::delete_salvo),
        )
        .route("/salvos/{id}/arm", post(salvos::arm_salvo))
        .route("/salvos/{id}/take", post(salvos::take_salvo))
        .route("/salvos/{id}/plan", post(salvos::plan_salvo))
        .route("/salvos/{id}/cancel", post(salvos::cancel_salvo))
        // Salvo parity (Conspect §11): fire a named salvo through the bus → 202.
        .route("/salvos/{id}/fire", post(account::fire_salvo))
        // Media-player transport surface (ADR-0057/ADR-0097): read + the
        // load/cue/play/pause/stop/seek verbs + the vamp-exit arm/take/cancel
        // triad, each 202 + op id onto the bounded command bus.
        .route(
            "/media/captures/capabilities",
            get(web_capture::capabilities),
        )
        .route("/media/captures", post(web_capture::create))
        // Windy Premium account (issue #470): admin-only, write-only secret.
        .route(
            "/integrations/windy",
            get(web_capture::windy_account)
                .put(web_capture::set_windy_account)
                .delete(web_capture::clear_windy_account),
        )
        .route(
            "/integrations/windy/verify",
            post(web_capture::verify_windy_account),
        )
        .route("/media/captures/{id}", get(web_capture::get))
        .route("/media/captures/{id}/preview", get(web_capture::preview))
        .route(
            "/media/captures/{id}/artifact",
            get(web_capture::artifact),
        )
        .route(
            "/media/captures/{id}/cancel",
            post(web_capture::cancel),
        )
        .route("/media/fills/{id}/recording", get(web_capture::recording))
        .route("/media/fills/{id}/disposable-previews/cleanup", post(web_capture::cleanup_disposable))
        .route("/media/fills/refresh", get(fill_refresh::list))
        .route(
            "/media/fills/{id}/refresh",
            get(fill_refresh::get)
                .put(fill_refresh::put)
                .delete(fill_refresh::delete),
        )
        .route("/media/players", get(media_players::list_players))
        .route("/media/players/{id}", get(media_players::get_player))
        .route("/media/players/{id}/status", get(media_players::get_player_status))
        .route("/media/players/{id}/load", post(media_players::load_player))
        .route("/media/players/{id}/load-operations/{operation}", get(media_players::load_operation))
        .route("/media/players/{id}/cue", post(media_players::cue_player))
        .route("/media/players/{id}/play", post(media_players::play_player))
        .route("/media/players/{id}/pause", post(media_players::pause_player))
        .route("/media/players/{id}/stop", post(media_players::stop_player))
        .route("/media/players/{id}/seek", post(media_players::seek_player))
        .route("/media/players/{id}/exit/arm", post(media_players::arm_exit))
        .route("/media/players/{id}/exit/take", post(media_players::take_exit))
        .route(
            "/media/players/{id}/exit/cancel",
            post(media_players::cancel_exit),
        )
        // Per-stream crosspoint routing (RT-11): classify (plan) + apply (take).
        .route("/switcher/{me}", get(switcher::get_switcher))
        .route("/switcher/plan", post(switcher::plan_switcher))
        .route("/switcher/commands/{kind}", post(switcher::submit_switcher))
        .route(
            "/metrics/program",
            get(crate::program_metrics::get_program_metrics),
        )
        .route(
            "/metrics/frontdoor",
            get(crate::frontdoor_metrics::get_frontdoor_metrics),
        )
        .route("/routing", get(routing::get_routing))
        .route("/routing/plan", post(routing::plan_route))
        .route("/routing/output/take", post(output_routing::take_output))
        .route("/routing/{kind}/take", post(routing::take_route))
        // Tally operator surface: read resolved state, profiles, manual override.
        .route("/tally", get(tally::list_tally))
        .route(
            "/tally/override",
            axum::routing::put(tally::set_override).delete(tally::clear_override),
        )
        .route("/tally/profiles", get(tally::list_profiles))
        .route(
            "/tally/profiles/{id}",
            get(tally::get_profile)
                .put(tally::put_profile)
                .delete(tally::delete_profile),
        )
        // Live preview snapshots (program + per-input JPEG stills). These are
        // the JPEG-ladder fallback, NOT WebRTC media signalling — they stay
        // outside the media-signalling CORS scope (ADR-0048 §9). The WebRTC
        // media-signalling routes (capabilities + WHIP + WHEP-serve +
        // preview-WHEP) live in `signalling_router`, which `crate::router` merges
        // **with its CORS layer** so the allow-list applies only to them.
        .route("/preview/program.jpg", get(preview::program_jpeg))
        .route("/preview/switcher/{me}/preview.jpg", get(preview::switcher_preview_jpeg))
        .route("/preview/inputs", get(preview::list_input_ids))
        .route("/vision/{id}", post(vision::request))
        .route("/speech/{id}", post(crate::speech::request))
        .route("/preview/wall", get(preview::wall_geometry))
        .route("/preview/inputs/{id}", get(preview::input_jpeg))
        // Read-only change audit log.
        .route("/audit", get(audit::list_audit))
        .route("/connected-apps", get(connected_apps::list))
        .route(
            "/connected-apps/{id}",
            axum::routing::delete(connected_apps::disconnect),
        )
        .route(
            "/registered-apps",
            get(registered_apps::list).post(registered_apps::add),
        )
        .route(
            "/registered-apps/{client_id}",
            axum::routing::delete(registered_apps::remove),
        )
        // (The Conspect account / licensing / telemetry / support routes are
        // merged from `conspect_router()` above.)
        // Config-as-code export: the live stores rendered as multiview.toml.
        .route("/config/export", get(config::export_config))
        // The config-file watch status (ADR-W020): read-only, honest
        // "not watched" default. A static segment, so it never collides with
        // the `{target}` capture below (axum prefers static matches).
        .route("/config/watch-status", get(config::watch_status))
        // The Boot/Loaded/Running config model (ADR-W024). Static segments, so
        // they never collide with the `{target}` capture below: the divergence
        // indicator (read), revert-to-start (Running := Loaded, live), and
        // promote (write Running to the boot file via the ADR-W020 seam).
        .route("/config/boot-model", get(config::boot_model_status))
        .route(
            "/config/revert-to-start",
            post(config::revert_to_start),
        )
        .route("/config/promote", post(config::promote_to_boot))
        // Config versioning: history + commit, single revision, diff, rollback.
        .route(
            "/config/{target}",
            get(config::list_history).put(config::commit_revision),
        )
        .route("/config/{target}/rev/{revision}", get(config::get_revision))
        .route("/config/{target}/diff", get(config::diff_revisions))
        .route(
            "/config/{target}/rollback",
            post(config::rollback_revision),
        )
}

/// Build the **WebRTC media-signalling** routes (without their CORS layer, which
/// [`crate::router`] applies). These are the routes ADR-0048 §9 scopes
/// `webrtc.cors_allow_origins` to: preview transport capabilities, the
/// preview-WHEP focus routes, WHIP ingest, and WHEP-serve output — the surface a
/// browser served from a web origin negotiates against. Kept separate from
/// [`api_router`] so the CORS allow-list applies **only** here.
pub fn signalling_router() -> Router<AppState> {
    Router::new()
        // Preview transport capabilities (WHEP vs the JPEG ladder, ADR-P006).
        .route("/preview/capabilities", get(preview::capabilities))
        .route("/preview/program/moq", post(moq::program_open))
        .route("/preview/program/moq/{lease_id}", axum::routing::delete(moq::program_close))
        .route("/preview/wall/moq", post(moq::wall_open))
        .route("/preview/wall/moq/{lease_id}", axum::routing::delete(moq::wall_close))
        .route("/preview/inputs/{id}/moq", post(moq::input_open))
        .route("/preview/inputs/{id}/moq/{lease_id}", axum::routing::delete(moq::input_close))
        .route("/preview/outputs/{id}/moq", post(moq::output_open))
        // Android connect engine sessions (conspect#1070 step 4).
        .route(
            "/account/sessions",
            post(account_sessions::open).get(account_sessions::list),
        )
        .route("/account/status", get(account_sessions::status))
        .route(
            "/account/sessions/{session_id}",
            axum::routing::delete(account_sessions::close),
        )
        .route("/preview/outputs/{id}/moq/{lease_id}", axum::routing::delete(moq::output_close))
        // WHEP focus sessions (sub-second WebRTC preview) per scope: SDP offer
        // in -> 201 + answer SDP + Location; DELETE the resource to release.
        .route("/preview/wall/whep", post(preview::wall_whep_open))
        .route("/preview/wall/whep/{session_id}", axum::routing::delete(preview::wall_whep_close))
        .route("/preview/program/whep", post(preview::program_whep_open))
        .route("/preview/program/ice-config", get(preview::program_ice_config).layer(axum::middleware::map_response(preview::ice_no_store)))
        .route("/preview/inputs/{id}/ice-config", get(preview::input_ice_config).layer(axum::middleware::map_response(preview::ice_no_store)))
        .route(
            "/preview/program/whep/{session_id}",
            axum::routing::delete(preview::program_whep_close),
        )
        .route("/preview/inputs/{id}/whep", post(preview::input_whep_open))
        .route(
            "/preview/inputs/{id}/whep/{session_id}",
            axum::routing::delete(preview::input_whep_close),
        )
        .route("/preview/outputs/{id}/whep", post(preview::output_whep_open))
        .route(
            "/preview/outputs/{id}/whep/{session_id}",
            axum::routing::delete(preview::output_whep_close),
        )
        // WHIP ingest (RFC 9725): a WebRTC contribution publisher POSTs an SDP
        // offer to the source-derived endpoint -> 201 + answer SDP + Location;
        // DELETE the session resource to tear it down. PATCH is 405 (vanilla
        // ICE, no trickle/restart); OPTIONS is the CORS preflight (ADR-T014 §2).
        .route(
            "/whip/{source_id}",
            post(whip::whip_publish).options(whip::whip_options),
        )
        .route(
            "/whip/{source_id}/sessions/{session_id}",
            axum::routing::delete(whip::whip_delete).patch(whip::whip_patch),
        )
        // WHEP-serve output viewers (ADR-0049 §5.1): a browser POSTs an SDP offer
        // to the output-derived endpoint -> 201 + answer SDP + Location, then
        // receives the real encoded program over SRTP; DELETE the session resource
        // to release the viewer slot. PATCH is 405 (vanilla ICE); OPTIONS is the
        // CORS preflight. A real-output surface distinct from the preview focus
        // WHEP routes above.
        .route(
            "/whep/{output_id}",
            post(whep_output::whep_view).options(whep_output::whep_options),
        )
        .route(
            "/whep/{output_id}/sessions/{session_id}",
            axum::routing::delete(whep_output::whep_delete).patch(whep_output::whep_patch),
        )
}
