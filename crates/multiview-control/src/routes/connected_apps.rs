//! `/api/v1/connected-apps`: the apps that signed in to `/mcp` in a browser
//! (#1072). For an unscoped administrator only; no secret is ever returned.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

use crate::auth::{Action, Principal};
use crate::error::{ControlError, ControlResult};
use crate::oauth::http::{audit_ended, retry_after, Site, APP_KIND, STORAGE_RETRY};
use crate::oauth::table::{Access, Client, Grant, ABSOLUTE_TTL};
use crate::oauth::GrantId;
use crate::problem::Problem;
use crate::state::AppState;

/// One connected app.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConnectedApp {
    /// Its id. Audit entries name the app as `oauth:<id>`.
    pub id: String,
    /// The app's client id: the web address of its description, or the id of a
    /// registered app.
    pub client_id: String,
    /// The host of that address, which is the verified identity. For a
    /// registered app: the host its sign-in returned to, which nothing verified.
    pub client_host: String,
    /// The name the app claims; any app can claim any name. For a registered
    /// app: the name an administrator gave it.
    pub claimed_name: String,
    /// Only for a registered app: its client id in `/api/v1/registered-apps`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub registered_app_id: Option<String>,
    /// What the operator allowed. The app never exceeds its key's current role.
    pub access: Access,
    /// The Conspect key the operator signed in with.
    pub parent_key_id: String,
    /// When it connected, Unix seconds.
    pub connected_at: u64,
    /// When it last called or renewed its access, Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<u64>,
    /// When it is disconnected at the latest, Unix seconds.
    pub expires_at: u64,
}

/// The connected apps, and where to connect another.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConnectedApps {
    /// The address to add in an MCP client, from the configured public origin.
    /// `null` when the front door does not serve browser sign-in.
    #[cfg_attr(feature = "openapi", schema(required = true))]
    pub sign_in_url: Option<String>,
    /// Every connected app, oldest first.
    pub apps: Vec<ConnectedApp>,
}

impl From<Grant> for ConnectedApp {
    fn from(grant: Grant) -> Self {
        let registered_app_id = grant.client.app().map(|id| id.to_string());
        let (client_id, client_host, claimed_name) = match grant.client {
            Client::Document(app) => (app.id, app.host, app.name),
            Client::Registered(app) => (app.id.to_string(), app.return_host, app.name),
        };
        Self {
            id: grant.id.to_string(),
            client_id,
            client_host,
            claimed_name,
            registered_app_id,
            access: grant.access,
            parent_key_id: grant.parent_key_id,
            connected_at: grant.created_at,
            last_used_at: grant.last_used_at,
            expires_at: grant.created_at.saturating_add(ABSOLUTE_TTL),
        }
    }
}

/// The list names every key and app, so a scoped principal gets none of it.
pub(super) fn authorize(principal: &Principal) -> ControlResult<()> {
    principal.role.require(Action::Administer)?;
    if principal.is_global() {
        Ok(())
    } else {
        Err(ControlError::Forbidden(
            "connected apps require an unscoped administrator".to_owned(),
        ))
    }
}

/// `GET /api/v1/connected-apps` — apps connected by browser sign-in (role: admin).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/connected-apps",
        operation_id = "list_connected_apps",
        tag = "connected-apps",
        responses(
            (status = 200, description = "Every connected app, and the address to connect another. The answer is the same on every listener.", body = ConnectedApps),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not an unscoped administrator.", body = crate::problem::Problem),
        ),
        security(("bearer_auth" = [])),
    )
)]
pub(crate) async fn list(
    State(state): State<AppState>,
    principal: Principal,
) -> ControlResult<Json<ConnectedApps>> {
    authorize(&principal)?;
    let mut apps: Vec<ConnectedApp> = state
        .oauth
        .as_ref()
        .map(|oauth| oauth.grants())
        .unwrap_or_default()
        .into_iter()
        .map(Into::into)
        .collect();
    apps.sort_by(|a, b| (a.connected_at, &a.id).cmp(&(b.connected_at, &b.id)));
    Ok(Json(ConnectedApps {
        sign_in_url: Site::sign_in_url(&state),
        apps,
    }))
}

/// `DELETE /api/v1/connected-apps/{id}` — disconnect an app (role: admin).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        delete,
        path = "/api/v1/connected-apps/{id}",
        operation_id = "disconnect_app",
        tag = "connected-apps",
        params(("id" = String, Path, description = "Connected-app id.")),
        responses(
            (status = 204, description = "Disconnected. Its tokens are refused from now on, also after a restart."),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not an unscoped administrator.", body = crate::problem::Problem),
            (status = 404, description = "No such app is connected: it was already disconnected, or it expired.", body = crate::problem::Problem),
            (status = 503, description = "`connected-app-storage`: the change could not be saved. The app is refused now but may be able to connect again after a restart. Try again.", body = crate::problem::Problem),
        ),
        security(("bearer_auth" = [])),
    )
)]
pub(crate) async fn disconnect(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> ControlResult<Response> {
    authorize(&principal)?;
    let missing = || ControlError::NotFound {
        kind: APP_KIND,
        id: id.clone(),
    };
    let grant = GrantId::parse(&id).ok_or_else(missing)?;
    let oauth = state.oauth.as_ref().ok_or_else(missing)?;
    match oauth.revoke(grant).await {
        Ok(Some(gone)) => {
            let key_id = gone.id.key_id();
            audit_ended(
                &state,
                &principal.key_id,
                &key_id,
                &gone.parent_key_id,
                "disconnected by an administrator",
            );
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Ok(None) => Err(missing()),
        Err(error) => {
            tracing::warn!(%error, "connected app could not be removed from storage");
            let mut response = Problem::new(
                503,
                "connected-app-storage",
                "Connected-app storage unavailable",
            )
            .with_detail(
                "The change could not be saved. The app is refused now but may be able to connect \
                 again after a restart. Try again."
                    .to_owned(),
            )
            .into_response();
            retry_after(&mut response, STORAGE_RETRY);
            Ok(response)
        }
    }
}
