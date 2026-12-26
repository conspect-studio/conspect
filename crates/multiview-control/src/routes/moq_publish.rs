//! `MoQ` ingest lease routes under `/api/v1/sources/{id}/moq-publish`.
//!
//! * `POST` exchanges an `Authorization: Bearer` credential for a lease whose
//!   `url` carries a short-lived single-use ticket (the only thing the QUIC
//!   CONNECT accepts).
//! * `GET …/{lease_id}` returns the publish status (media confirmation).
//! * `DELETE …/{lease_id}?generation=` ends the lease and its live session.
//!
//! Every route authorizes the credential against THIS source id before
//! touching the hub (BOLA). Errors are RFC 9457 problems. The ticket appears
//! only in the `201` body and is never logged.

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use multiview_moq::ingest::{Degradation, EndReason, LeaseReject, TokenIssueReject};

use crate::moq_publish::{self, CredentialReject, MoqIngest};
pub use crate::moq_publish_api::{
    MoqPublishLease, MoqPublishReceiving, MoqPublishRevoked, MoqPublishStatus, MoqPublishTracks,
};
use crate::problem::Problem;
use crate::state::AppState;

#[derive(serde::Deserialize)]
pub(crate) struct GenerationQuery {
    generation: u64,
}

fn base(source_id: &str) -> String {
    format!("/api/v1/sources/{source_id}/moq-publish")
}

fn unavailable(source_id: &str) -> Response {
    with_retry_after(
        Problem::new(503, "moq-unavailable", "MoQ ingest unavailable")
            .with_detail("this engine has no MoQ ingest endpoint wired")
            .with_instance(base(source_id))
            .into_response(),
        30,
    )
}

fn credential_problem(source_id: &str, reject: CredentialReject) -> Response {
    match reject {
        CredentialReject::Unauthorized => {
            let mut response = Problem::new(401, "unauthorized", "Authentication required")
                .with_detail("a MoQ publish lease requires an engine session, a Write API key or the source token")
                .with_instance(base(source_id))
                .into_response();
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
            response
        }
        CredentialReject::Forbidden => Problem::new(403, "forbidden", "Not authorized to publish")
            .with_detail("the presented credential may not publish to this source")
            .with_instance(base(source_id))
            .into_response(),
        CredentialReject::Unavailable => with_retry_after(
            Problem::new(503, "account-unavailable", "Account check unavailable")
                .with_instance(base(source_id))
                .into_response(),
            5,
        ),
        // The account session ended: the slug says why, exactly as WHIP
        // and WHEP answer it (`member-removed`, `engine-unlinked`, …).
        CredentialReject::Ended(slug) => Problem::new(410, slug, "Account session ended")
            .with_instance(base(source_id))
            .into_response(),
        CredentialReject::TokenChanged => {
            Problem::new(403, "moq-token-changed", "Source token changed")
                .with_detail(
                    "the operator changed or removed this source's publish token; \
             a person must give the publisher the new one (retrying will not help)",
                )
                .with_instance(base(source_id))
                .into_response()
        }
    }
}

/// Add `Retry-After: <secs>` (delta-seconds) to a capacity refusal.
fn with_retry_after(mut response: Response, secs: u64) -> Response {
    if let Ok(value) = header::HeaderValue::from_str(&secs.max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn not_found(source_id: &str) -> Response {
    Problem::new(404, "not-found", "Not a MoQ ingest source")
        .with_detail(format!(
            "{source_id:?} is not a configured moq source or lease"
        ))
        .with_instance(base(source_id))
        .into_response()
}

/// Authorize the request for `source_id`, or the refusal response.
///
/// The credential is checked BEFORE the source is looked up: a caller that
/// does not authenticate gets the same answer (401 without a bearer, 403
/// with one) for an unknown source as for a known one. Only an
/// authenticated caller (engine session, Write key) learns that a source
/// does not exist (404).
fn admit(
    state: &AppState,
    headers: &HeaderMap,
    source_id: &str,
) -> Result<(MoqIngest, moq_publish::Credential), Response> {
    let Some(ingest) = state.moq_ingest.clone() else {
        return Err(unavailable(source_id));
    };
    let bearer = moq_publish::bearer(headers);
    let credential = moq_publish::resolve(state, bearer.as_deref(), source_id)
        .map_err(|e| credential_problem(source_id, e))?;
    match &credential {
        moq_publish::Credential::SourceToken(token) => {
            ingest
                .hub
                .check_token(source_id, token)
                .map_err(|reject| credential_problem(source_id, token_reject(reject)))?;
        }
        moq_publish::Credential::Request(_) => {
            if ingest.hub.policy(source_id).is_none() {
                return Err(not_found(source_id));
            }
        }
    }
    Ok((ingest, credential))
}

/// A refused static token, as a credential refusal. An unknown source, a
/// source without a token and a wrong token all answer the same 403.
const fn token_reject(reject: TokenIssueReject) -> CredentialReject {
    match reject {
        TokenIssueReject::Changed => CredentialReject::TokenChanged,
        TokenIssueReject::NotFound
        | TokenIssueReject::NoToken
        | TokenIssueReject::Mismatch
        | TokenIssueReject::Lease(_) => CredentialReject::Forbidden,
    }
}

fn rfc3339(at: std::time::SystemTime) -> String {
    let secs = at
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    chrono::DateTime::from_timestamp(i64::try_from(secs).unwrap_or(i64::MAX), 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

fn ms_until(at: std::time::SystemTime) -> u64 {
    at.duration_since(std::time::SystemTime::now())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// `POST /api/v1/sources/{id}/moq-publish`: credential → lease.
pub(crate) async fn open(
    State(state): State<AppState>,
    Path(source_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (ingest, credential) = match admit(&state, &headers, &source_id) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let identity_kind = credential.kind().to_owned();
    let issued = match credential {
        moq_publish::Credential::Request(request) => ingest.hub.issue(&source_id, request),
        moq_publish::Credential::SourceToken(token) => {
            match ingest
                .hub
                .issue_with_token(&source_id, &token, moq_publish::token_request())
            {
                Ok(lease) => Ok(lease),
                Err(TokenIssueReject::Lease(reject)) => Err(reject),
                // Checked in `admit`; a config change since gives the same
                // answers as there (never a 404 to a token holder).
                Err(reject) => return credential_problem(&source_id, token_reject(reject)),
            }
        }
    };
    match issued {
        Ok(lease) => {
            state.audit(
                &format!("moq-publish:{identity_kind}"),
                crate::audit::AuditAction::Command,
                "moq-ingest",
                &source_id,
                Some(serde_json::json!({ "command": "publish-lease", "lease": lease.lease_id })),
            );
            let body = MoqPublishLease {
                url: ingest.dial_url(&source_id, &lease.ticket),
                lease_id: lease.lease_id.clone(),
                generation: lease.generation,
                broadcast: source_id.clone(),
                protocol: ingest.protocol.clone(),
                tracks: MoqPublishTracks {
                    camera: lease.grants.camera,
                    mic: lease.grants.mic,
                },
                ticket_expires_in_ms: u64::try_from(multiview_moq::ingest::TICKET_TTL.as_millis())
                    .unwrap_or(u64::MAX),
                expires_at: rfc3339(lease.expires_at),
                expires_in_ms: ms_until(lease.expires_at),
            };
            (
                StatusCode::CREATED,
                [
                    (
                        header::LOCATION,
                        format!("{}/{}", base(&source_id), lease.lease_id),
                    ),
                    (header::CACHE_CONTROL, "no-store".to_owned()),
                ],
                Json(body),
            )
                .into_response()
        }
        Err(LeaseReject::NotFound) => not_found(&source_id),
        Err(reject @ LeaseReject::Conflict) => with_retry_after(
            Problem::new(
                409,
                "moq-publisher-conflict",
                "Another publisher holds this source",
            )
            .with_detail(
                "a different publisher is live or reserved for redial on this source; \
                     it frees on that publisher's stop, an operator end, or the grace lapsing",
            )
            .with_instance(base(&source_id))
            .into_response(),
            ingest.hub.retry_after(&source_id, reject),
        ),
        Err(reject @ LeaseReject::Capacity) => with_retry_after(
            Problem::new(429, "moq-capacity", "Too many pending leases")
                .with_instance(base(&source_id))
                .into_response(),
            ingest.hub.retry_after(&source_id, reject),
        ),
        Err(LeaseReject::Forbidden) => credential_problem(&source_id, CredentialReject::Forbidden),
    }
}

/// `GET /api/v1/sources/{id}/moq-publish/{lease_id}`: publish status.
pub(crate) async fn status(
    State(state): State<AppState>,
    Path((source_id, lease_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let (ingest, _) = match admit(&state, &headers, &source_id) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let Some(s) = ingest.hub.status(&source_id, &lease_id) else {
        return not_found(&source_id);
    };
    let body = MoqPublishStatus {
        lease_id: s.lease_id,
        generation: s.generation,
        state: s.state.as_str(),
        receiving: MoqPublishReceiving {
            video: s.video,
            audio: s.audio,
        },
        decoded_keyframe: s.decoded_keyframe,
        dropped_units: s.dropped_units,
        last_media_ms_ago: s.last_media_ms_ago,
        tally: "unknown",
        end_reason: s.end_reason.map(EndReason::as_str),
        refusal: match s.end_reason {
            Some(EndReason::Refused(r)) => Some(r.as_str()),
            _ => None,
        },
        degraded: s.degraded.map(Degradation::as_str),
        reserved_ms: s.reserved_ms,
        lead_ms: s.lead_ms,
        audio_reanchors: s.audio_reanchors,
        audio_late_discarded_ms: s.audio_late_discarded_ms,
    };
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// `DELETE /api/v1/sources/{id}/moq-publish/{lease_id}?generation=`.
pub(crate) async fn close(
    State(state): State<AppState>,
    Path((source_id, lease_id)): Path<(String, String)>,
    Query(query): Query<GenerationQuery>,
    headers: HeaderMap,
) -> Response {
    let (ingest, credential) = match admit(&state, &headers, &source_id) {
        Ok(v) => v,
        Err(response) => return response,
    };
    if !ingest.hub.release(&source_id, &lease_id, query.generation) {
        return not_found(&source_id);
    }
    // An account session's own stop drops exactly this leg (keyed by the
    // caller's session, so it can never detach another session's leg); the
    // session lives on in its redial grace.
    if let (moq_publish::Credential::Request(request), Some(grants)) =
        (&credential, state.publish_grants.as_ref())
    {
        if let Some(grant_id) = request.grant_id.as_deref() {
            grants.leg_gone(grant_id, &lease_id);
        }
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(MoqPublishRevoked {
            lease_id,
            generation: query.generation,
            revoked: true,
        }),
    )
        .into_response()
}
