//! `/api/v1/registered-apps`: apps that sign in to `/mcp` with a client id and
//! a client secret (#1139). For an unscoped administrator with a Conspect key.
//! The secret is in the answer that adds the app, and nowhere else.

use axum::extract::{Path, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::connected_apps::authorize;
use super::Authenticated;
use crate::audit::AuditAction;
use crate::auth::Principal;
use crate::cast_streams::AuthOrigin;
use crate::error::{ControlError, ControlResult};
use crate::oauth::http::{audit_ended, retry_after, STORAGE_RETRY};
use crate::oauth::registered::{App, AppId, NewApp, Unusable};
use crate::oauth::{OAuth, OAuthError};
use crate::problem::Problem;
use crate::state::AppState;

const KIND: &str = "registered-app";

/// One registered app. Its client secret is not stored and cannot be shown.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RegisteredApp {
    /// The OAuth client ID.
    pub client_id: String,
    /// The name an administrator gave it.
    pub name: String,
    /// Where a sign-in may return to.
    pub redirect_uris: Vec<String>,
    /// When it was added, Unix seconds.
    pub added_at: u64,
}

/// Every registered app.
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RegisteredApps {
    /// Whether apps can be added. `false` when browser sign-in is off, or when
    /// the stored list cannot be used.
    pub available: bool,
    /// The apps, oldest first.
    pub apps: Vec<RegisteredApp>,
}

/// The app to add.
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "app", rename_all = "snake_case", deny_unknown_fields)]
pub enum NewRegisteredApp {
    /// Home Assistant.
    HomeAssistant {
        /// The name to show, at most 80 characters. Default: Home Assistant.
        #[serde(default)]
        name: Option<String>,
        /// Leave out to return through My Home Assistant, as Home Assistant
        /// does by default. Without My Home Assistant: the start of the address
        /// that opens Home Assistant, for example `https://home.example.com`.
        #[serde(default)]
        address: Option<String>,
    },
    /// Any other app.
    Other {
        /// The name to show, at most 80 characters.
        name: String,
        /// 1 to 8 addresses that a sign-in may return to. Each is HTTPS with a
        /// host name, or HTTP to `localhost`, `127.0.0.1` or `[::1]` (any port).
        redirect_uris: Vec<String>,
    },
}

impl TryFrom<NewRegisteredApp> for NewApp {
    type Error = Unusable;

    fn try_from(new: NewRegisteredApp) -> Result<Self, Unusable> {
        match new {
            NewRegisteredApp::HomeAssistant { name, address } => Self::home_assistant(
                name.as_deref().unwrap_or("Home Assistant"),
                address.as_deref(),
            ),
            NewRegisteredApp::Other {
                name,
                redirect_uris,
            } => Self::new(&name, redirect_uris),
        }
    }
}

/// The new app, with its secret.
#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AddedApp {
    /// The app.
    #[serde(flatten)]
    pub app: RegisteredApp,
    /// The OAuth client secret. It is shown only here. To get another one,
    /// remove the app and add it again.
    pub client_secret: String,
}

/// Never print the secret.
impl std::fmt::Debug for AddedApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddedApp")
            .field("app", &self.app)
            .finish_non_exhaustive()
    }
}

impl From<App> for RegisteredApp {
    fn from(app: App) -> Self {
        Self {
            client_id: app.id.to_string(),
            name: app.name,
            redirect_uris: app.redirect_uris,
            added_at: app.added_at,
        }
    }
}

/// An unscoped administrator who sent a Conspect key.
fn admit(Authenticated(principal, origin): Authenticated) -> ControlResult<Principal> {
    authorize(&principal)?;
    if origin == AuthOrigin::ApiKey {
        Ok(principal)
    } else {
        Err(ControlError::Forbidden(
            "registered apps require a Conspect administrator key".to_owned(),
        ))
    }
}

/// The service, when registered apps can be used.
fn service(state: &AppState) -> Result<std::sync::Arc<OAuth>, Box<Response>> {
    let service = state.oauth.as_ref().filter(|oauth| oauth.apps().is_some());
    service.cloned().ok_or_else(|| {
        let problem = Problem::new(
            503,
            "registered-apps-unavailable",
            "Registered apps are not available",
        );
        let detail = "Browser sign-in is off, or the stored list of apps cannot be used. Check \
                      the front door settings and the server log.";
        Box::new(problem.with_detail(detail.to_owned()).into_response())
    })
}

fn failed(error: OAuthError, detail: &str) -> Response {
    tracing::warn!(%error, "registered apps could not be changed");
    if error == OAuthError::Full {
        return Problem::new(409, "registered-apps-full", "Too many registered apps")
            .with_detail("64 apps are registered. Remove one, then try again.".to_owned())
            .into_response();
    }
    let mut response = Problem::new(
        503,
        "connected-app-storage",
        "Connected-app storage unavailable",
    )
    .with_detail(detail.to_owned())
    .into_response();
    retry_after(&mut response, STORAGE_RETRY);
    response
}

/// `GET /api/v1/registered-apps` — registered apps (role: admin).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/registered-apps",
        operation_id = "list_registered_apps",
        tag = "connected-apps",
        responses(
            (status = 200, description = "Every registered app, without its secret.", body = RegisteredApps),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not an unscoped administrator with a Conspect key.", body = crate::problem::Problem),
        ),
        security(("bearer_auth" = [])),
    )
)]
pub(crate) async fn list(
    State(state): State<AppState>,
    caller: Authenticated,
) -> ControlResult<Json<RegisteredApps>> {
    admit(caller)?;
    let apps = state.oauth.as_ref().and_then(|oauth| oauth.apps());
    Ok(Json(RegisteredApps {
        available: apps.is_some(),
        apps: apps
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect(),
    }))
}

/// `POST /api/v1/registered-apps` — register an app (role: admin).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        post,
        path = "/api/v1/registered-apps",
        operation_id = "add_registered_app",
        tag = "connected-apps",
        request_body = NewRegisteredApp,
        responses(
            (status = 201, description = "Added. The only answer that has the client secret.", body = AddedApp),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not an unscoped administrator with a Conspect key.", body = crate::problem::Problem),
            (status = 409, description = "`registered-apps-full`: 64 apps are registered. Also `config_locked`.", body = crate::problem::Problem),
            (status = 422, description = "The name or an address cannot be used. The detail starts with the field.", body = crate::problem::Problem),
            (status = 503, description = "`connected-app-storage`: the app could not be saved and was not added; try again. `registered-apps-unavailable`: browser sign-in is off, or the stored list cannot be used.", body = crate::problem::Problem),
        ),
        security(("bearer_auth" = [])),
    )
)]
pub(crate) async fn add(
    State(state): State<AppState>,
    caller: Authenticated,
    Json(new): Json<NewRegisteredApp>,
) -> ControlResult<Response> {
    let admin = admit(caller)?;
    let new = NewApp::try_from(new).map_err(|e| ControlError::Validation(e.to_string()))?;
    let oauth = match service(&state) {
        Ok(oauth) => oauth,
        Err(response) => return Ok(*response),
    };
    // Finished and audited also when the client goes away.
    crate::audit::detached(async move {
        let added = match oauth.add_app(new).await {
            Ok(added) => added,
            Err(error) => {
                return failed(
                    error,
                    "The app could not be saved. It was not added. Try again.",
                )
            }
        };
        let app = RegisteredApp::from(added.app);
        tracing::info!(client = %app.client_id, "registered app added");
        let detail = json!({"name": app.name, "redirect_uris": app.redirect_uris});
        let id = app.client_id.clone();
        state.audit(&admin.key_id, AuditAction::Create, KIND, &id, Some(detail));
        let body = Json(AddedApp {
            app,
            client_secret: added.secret,
        });
        let mut response = (StatusCode::CREATED, body).into_response();
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    })
    .await
}

/// `DELETE /api/v1/registered-apps/{client_id}` — remove an app and disconnect
/// it (role: admin).
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        delete,
        path = "/api/v1/registered-apps/{client_id}",
        operation_id = "remove_registered_app",
        tag = "connected-apps",
        params(("client_id" = String, Path, description = "The app's client ID.")),
        responses(
            (status = 204, description = "Removed, with all its connections. Its secret and tokens are refused from now on, also after a restart."),
            (status = 401, description = "Missing or invalid credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not an unscoped administrator with a Conspect key.", body = crate::problem::Problem),
            (status = 404, description = "No such app is registered.", body = crate::problem::Problem),
            (status = 503, description = "`connected-app-storage`: the change could not be saved. The app is refused now but may be able to connect again after a restart. Try again. `registered-apps-unavailable`: browser sign-in is off, or the stored list cannot be used; no registered app has access.", body = crate::problem::Problem),
        ),
        security(("bearer_auth" = [])),
    )
)]
pub(crate) async fn remove(
    State(state): State<AppState>,
    caller: Authenticated,
    Path(client_id): Path<String>,
) -> ControlResult<Response> {
    let admin = admit(caller)?;
    let missing = || ControlError::NotFound {
        kind: KIND,
        id: client_id.clone(),
    };
    let oauth = match service(&state) {
        Ok(oauth) => oauth,
        Err(response) => return Ok(*response),
    };
    let id = AppId::parse(&client_id).ok_or_else(missing)?;
    let gone = crate::audit::detached(async move {
        let removed = match oauth.remove_app(id).await {
            Ok(Some(removed)) => removed,
            Ok(None) => return None,
            Err(error) => {
                let detail = "The change could not be saved. The app is refused now but may be \
                              able to connect again after a restart. Try again.";
                return Some(failed(error, detail));
            }
        };
        let client = removed.app.id.to_string();
        tracing::info!(%client, connections = removed.grants.len(), "registered app removed");
        let detail = json!({"name": removed.app.name, "connections": removed.grants.len()});
        state.audit(
            &admin.key_id,
            AuditAction::Delete,
            KIND,
            &client,
            Some(detail),
        );
        for grant in &removed.grants {
            let grant_id = grant.id.key_id();
            audit_ended(
                &state,
                &admin.key_id,
                &grant_id,
                &grant.parent_key_id,
                "its registered app was removed",
            );
        }
        Some(StatusCode::NO_CONTENT.into_response())
    })
    .await?;
    gone.ok_or_else(missing)
}
