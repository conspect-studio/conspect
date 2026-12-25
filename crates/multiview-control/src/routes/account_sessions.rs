//! Engine sessions opened with a backend account grant (Android connect,
//! conspect#1070 step 4) under `/api/v1/account/sessions`.
//!
//! * `POST` with `Authorization: Bearer cgr1.…` redeems the grant **once** and
//!   returns a `ces1.` session token (shown once, stored only as a digest).
//! * `GET` (Admin API key) lists live sessions, never their tokens.
//! * `DELETE /{session_id}` ends a session: the session's own `ces1.` token, or
//!   an Admin API key (the operator's local end, which works with the uplink
//!   down).
//!
//! The session token is then accepted by WHIP, WHEP, the `MoQ` output lease and
//! the `MoQ` publish route for exactly the session's object and operations
//! ([`crate::account_grant`]). Errors are RFC 9457.

use std::time::SystemTime;

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::account_grant::{AccountGrants, AccountReject};
use crate::auth::{Action, Principal};
use crate::problem::Problem;
use crate::state::AppState;

/// The bearer token of a request, if any.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim)
}

/// The session token of a request, when its bearer is one.
pub(crate) fn session_token(headers: &HeaderMap) -> Option<&str> {
    bearer(headers).filter(|t| AccountGrants::is_session_token(t))
}

/// Map an [`AccountReject`] onto its problem response.
pub(crate) fn account_reject_response(reject: AccountReject, instance: &str) -> Response {
    let (status, slug, title) = match reject {
        AccountReject::Unauthorized => (401, "unauthorized", "Authentication required"),
        AccountReject::Forbidden => (403, "forbidden", "Not authorized by this account session"),
        // The slug says why, so the app knows whether to wait for a person
        // (contract draft 3, stable reason codes).
        AccountReject::Ended(reason) => (410, reason.slug(), "Account session ended"),
        AccountReject::Unavailable => (
            503,
            "account-grants-unavailable",
            "Account grants are not available on this engine",
        ),
    };
    let mut response = Problem::new(status, slug, title)
        .with_instance(instance.to_owned())
        .into_response();
    if status == 503 {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from_static("5"));
    }
    if status == 401 {
        if let Ok(value) = header::HeaderValue::from_str("Bearer") {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
    }
    response
}

const BASE: &str = "/api/v1/account/sessions";

/// `POST /api/v1/account/sessions` — redeem a grant once.
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/account/sessions",
        tag = "account",
        responses(
            (status = 201, description = "Session opened; the token is shown once.", body = crate::account_grant::OpenedSession),
            (status = 401, description = "No or garbled grant.", body = crate::problem::Problem),
            (status = 403, description = "Grant refused (signature, key, audience, expiry, replay, revoke, mix-minus).", body = crate::problem::Problem),
            (status = 503, description = "Account grants are not enabled on this engine.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn open(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(grant) = bearer(&headers).filter(|t| AccountGrants::is_grant(t)) else {
        return account_reject_response(AccountReject::Unauthorized, BASE);
    };
    match state.account_grants.redeem(grant, SystemTime::now()) {
        Ok(opened) => {
            state.audit(
                &format!("account-session:{}", opened.session_id),
                crate::audit::AuditAction::Command,
                "account-session",
                &opened.object_id,
                Some(serde_json::json!({ "command": "session-open" })),
            );
            (
                StatusCode::CREATED,
                [
                    (header::CACHE_CONTROL, "no-store".to_owned()),
                    (header::LOCATION, format!("{BASE}/{}", opened.session_id)),
                ],
                Json(opened),
            )
                .into_response()
        }
        Err(reject) => account_reject_response(reject, BASE),
    }
}

/// `GET /api/v1/account/sessions` — live sessions (Admin).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/account/sessions",
        tag = "account",
        responses(
            (status = 200, description = "Live account sessions (no tokens).", body = [crate::account_grant::SessionView]),
            (status = 401, description = "No API key.", body = crate::problem::Problem),
            (status = 403, description = "Not an Admin key.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn list(State(state): State<AppState>, principal: Principal) -> Response {
    if let Err(err) = principal.role.require(Action::Administer) {
        return err.into_response();
    }
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(state.account_grants.sessions()),
    )
        .into_response()
}

/// The engine's account-grant health for the operator (decisions D1, D3).
#[derive(serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub(crate) struct AccountStatus {
    /// Whether account grants are configured.
    enabled: bool,
    /// Where the session store was restored from at start.
    store: crate::account_grant::StoreStatus,
    /// The engine clock against the backend's, when measured.
    #[serde(rename = "clockSkew")]
    clock_skew: Option<crate::account_grant::ClockSkew>,
    /// Whether the backend confirmed this engine's revokes recently.
    #[serde(rename = "authorisationRefreshed")]
    authorisation_refreshed: bool,
}

/// `GET /api/v1/account/status` — account-grant health (Admin).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/account/status",
        tag = "account",
        responses(
            (status = 200, description = "Store restore source, clock skew, refresh state.", body = AccountStatus),
            (status = 401, description = "No API key.", body = crate::problem::Problem),
            (status = 403, description = "Not an Admin key.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn status(State(state): State<AppState>, principal: Principal) -> Response {
    if let Err(err) = principal.role.require(Action::Administer) {
        return err.into_response();
    }
    let g = &state.account_grants;
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(AccountStatus {
            enabled: g.enabled(),
            store: g.store_status(),
            clock_skew: g.clock_skew(),
            authorisation_refreshed: g.authorisation_refreshed(std::time::SystemTime::now()),
        }),
    )
        .into_response()
}

/// `DELETE /api/v1/account/sessions/{session_id}` — end a session.
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        delete,
        path = "/api/v1/account/sessions/{session_id}",
        tag = "account",
        params(("session_id" = String, Path, description = "The engine session id.")),
        responses(
            (status = 204, description = "Ended; every transport of the session is closed."),
            (status = 401, description = "Not this session's token and no API key.", body = crate::problem::Problem),
            (status = 403, description = "Not an Admin key.", body = crate::problem::Problem),
            (status = 404, description = "No such live session.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn close(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    principal: Result<Principal, crate::error::ControlError>,
) -> Response {
    let instance = format!("{BASE}/{session_id}");
    if let Some(token) = session_token(&headers) {
        return match state.account_grants.close_own(token, &session_id) {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(reject) => account_reject_response(reject, &instance),
        };
    }
    let principal = match principal {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = principal.role.require(Action::Administer) {
        return err.into_response();
    }
    if state.account_grants.end_session(&session_id) {
        state.audit(
            &principal.key_id,
            crate::audit::AuditAction::Command,
            "account-session",
            &session_id,
            Some(serde_json::json!({ "command": "session-end" })),
        );
        StatusCode::NO_CONTENT.into_response()
    } else {
        Problem::new(404, "not-found", "Account session not found")
            .with_instance(instance)
            .into_response()
    }
}

/// Whether an SDP offer sends a media section of `kind` (`video`/`audio`) with a
/// non-zero port (a zero port rejects the section, RFC 3264 §6).
pub(crate) fn sdp_offers(offer: &str, kind: &str) -> bool {
    offer.lines().any(|line| {
        let mut parts = line
            .trim()
            .strip_prefix("m=")
            .unwrap_or("")
            .split_whitespace();
        parts.next() == Some(kind) && parts.next().is_some_and(|port| port != "0")
    })
}
