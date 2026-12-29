//! Recording one source on its own (ISO, #95): arm, disarm and status.
//! See `docs/architecture/iso-recorder.md`.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::audit::AuditAction;
use crate::auth::{Action, Principal};
use crate::error::{ControlError, ControlResult};
use crate::state::AppState;

/// How long a request waits for the disk before it answers without a result.
const WAIT: Duration = Duration::from_secs(5);

/// What the recording of a source is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RecordingState {
    /// Nothing is recorded.
    Idle,
    /// Armed, and waiting for the next key frame of the source.
    Waiting,
    /// A file is being written.
    Recording,
    /// Armed, but the disk is too full to begin a file.
    DiskFull,
    /// Armed, but the last write failed. It tries again.
    Failing,
    /// Armed, but a write to the disk does not return.
    Stuck,
    /// It should have started and could not. `last_error` says why.
    Refused,
}

/// The recording of one source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SourceRecordingView {
    /// The source id.
    pub id: String,
    /// What it is doing.
    pub state: RecordingState,
    /// Finished files since it was armed.
    pub files: u64,
    /// Bytes in those files.
    pub bytes: u64,
    /// Packets that were not recorded because the disk was too slow.
    pub lost_packets: u64,
    /// Sound tracks in the current recording; absent before the source has sent
    /// anything. 0 when the source has its sound in a connection of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_tracks: Option<u32>,
    /// The last error. Never a path or an address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl SourceRecordingView {
    /// The view of a source that is not recorded.
    #[must_use]
    pub fn idle(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            state: RecordingState::Idle,
            files: 0,
            bytes: 0,
            lost_packets: 0,
            audio_tracks: None,
            last_error: None,
        }
    }
}

/// Records sources. Arming and disarming use the disk and may block.
pub trait SourceRecorder: Send + Sync {
    /// Record `source` as its settings say, or say why not.
    ///
    /// # Errors
    /// The reason, for an operator: never a path or an address.
    fn arm(&self, source: &multiview_config::Source) -> Result<(), String>;

    /// End the recording of `id`. Nothing happens when there is none.
    fn disarm(&self, id: &str);

    /// The recording of `id`. Never blocks on a disk.
    fn status(&self, id: &str) -> SourceRecordingView;
}

/// A shared recorder.
pub type SharedSourceRecorder = Arc<dyn SourceRecorder>;

fn recorder(state: &AppState) -> ControlResult<&SharedSourceRecorder> {
    state
        .source_recorder
        .as_ref()
        .ok_or_else(|| ControlError::Conflict("this run cannot record sources".to_owned()))
}

/// Read the recording of a source (role: read; per-object authz).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/sources/{id}/recording",
        tag = "sources",
        params(("id" = String, Path, description = "Source id.")),
        responses(
            (status = 200, description = "What the recording is doing.", body = SourceRecordingView),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not authorized to read this source.", body = crate::problem::Problem),
            (status = 404, description = "No such source.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn get_recording(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> ControlResult<Json<SourceRecordingView>> {
    principal.role.require(Action::Read)?;
    crate::auth::authorize_object(&principal, &id)?;
    crate::routes::sources::accepted_source(&state, &id)?;
    Ok(Json(state.source_recorder.as_ref().map_or_else(
        || SourceRecordingView::idle(&id),
        |recorder| recorder.status(&id),
    )))
}

/// Arm the recording of a source (role: write; per-object authz; audited).
///
/// Uses the source's own recording settings. A source that is idle is started for as
/// long as the recording is armed. The body is the state right after the request,
/// normally `waiting`: a file begins at the next key frame.
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/sources/{id}/recording/arm",
        tag = "sources",
        params(("id" = String, Path, description = "Source id.")),
        responses(
            (status = 202, description = "Armed; the body is what the recording is doing.", body = SourceRecordingView),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not authorized to operate this source.", body = crate::problem::Problem),
            (status = 404, description = "No such source.", body = crate::problem::Problem),
            (status = 409, description = "It cannot be recorded; the detail says why.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn arm_recording(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    crate::auth::authorize_object(&principal, &id)?;
    let stored = crate::routes::sources::accepted_source(&state, &id)?;
    let recorder = Arc::clone(recorder(&state)?);
    let source = crate::routes::sources::parse_stored_source(&stored.resource.body)
        .ok_or_else(|| ControlError::Conflict("the source's settings cannot be read".to_owned()))?;
    let armed = Arc::clone(&recorder);
    let task = tokio::task::spawn_blocking(move || armed.arm(&source));
    match tokio::time::timeout(WAIT, task).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(reason))) => return Err(ControlError::Conflict(reason)),
        Ok(Err(_)) | Err(_) => {
            // Refused is refused: it must not begin by itself when the disk returns.
            end(&recorder, &id).await;
            return Err(ControlError::Conflict(
                "the recording folder does not answer".to_owned(),
            ));
        }
    }
    audit(&state, &principal, &id, "arm_recording");
    Ok((StatusCode::ACCEPTED, Json(recorder.status(&id))).into_response())
}

/// End the recording of a source (role: write; per-object authz; audited).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/sources/{id}/recording/disarm",
        tag = "sources",
        params(("id" = String, Path, description = "Source id.")),
        responses(
            (status = 202, description = "The recording ends; the body is what it is doing.", body = SourceRecordingView),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not authorized to operate this source.", body = crate::problem::Problem),
            (status = 404, description = "No such source.", body = crate::problem::Problem),
            (status = 409, description = "This run cannot record sources.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn disarm_recording(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> ControlResult<Response> {
    principal.role.require(Action::Write)?;
    crate::auth::authorize_object(&principal, &id)?;
    crate::routes::sources::accepted_source(&state, &id)?;
    let recorder = Arc::clone(recorder(&state)?);
    end(&recorder, &id).await;
    audit(&state, &principal, &id, "disarm_recording");
    Ok((StatusCode::ACCEPTED, Json(recorder.status(&id))).into_response())
}

/// End the recording of `id`, waiting a bounded time for its last file.
pub(crate) async fn end(recorder: &SharedSourceRecorder, id: &str) {
    let (ending, id) = (Arc::clone(recorder), id.to_owned());
    let task = tokio::task::spawn_blocking(move || ending.disarm(&id));
    let _ = tokio::time::timeout(WAIT, task).await;
}

fn audit(state: &AppState, principal: &Principal, id: &str, command: &str) {
    state.audit(
        &principal.key_id,
        AuditAction::Command,
        "source",
        id,
        Some(serde_json::json!({ "command": command })),
    );
}
