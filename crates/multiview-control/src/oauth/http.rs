//! The OAuth endpoints, mounted on the front door only.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::extract::{ConnectInfo, RawQuery, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::Engine as _;
use serde_json::json;

use super::client::{verify, Unverified};
use super::credentials::{self, Refusal};
use super::flow::{valid_challenge, Pending, Redemption};
use super::limits::Limit;
use super::page::{render, AppIdentity, Connect, KeyError, View, STYLE};
use super::redirect::Redirect;
use super::registered::AppId;
use super::service::CodeRefused;
use super::table::{Access, Caller, Client, Grant, Issued, Refused, ABSOLUTE_TTL, IDLE_TTL};
use super::{OAuth, OAuthError};
use crate::audit::AuditAction;
use crate::auth::Action;
use crate::mcp::discovery;
use crate::{AppState, Surface};

const MAX_BODY: usize = 16 * 1024;
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// `Retry-After` when a change could not be stored or queued.
pub(crate) const STORAGE_RETRY: Duration = Duration::from_secs(5);
/// Longest `state` kept for an app, bytes.
const MAX_STATE: usize = 4096;
/// `object_kind` of connected-app audit entries.
pub(crate) const APP_KIND: &str = "connected-app";
/// RFC 9728 metadata of `/mcp`, named by the 401 challenge.
pub(crate) const RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource/mcp";

/// `none` for apps with a metadata document, the others for registered apps.
const AUTH_METHODS: [&str; 3] = ["none", "client_secret_basic", "client_secret_post"];

/// Sign-in as served on one origin.
#[derive(Clone)]
pub(crate) struct Site {
    pub(crate) oauth: Arc<OAuth>,
    /// The issuer: the trusted configured HTTPS origin.
    pub(crate) issuer: Arc<str>,
}

impl Site {
    /// `None` when sign-in is not served: on the admin listener, when it is
    /// off, with authentication disabled, or without a trusted HTTPS origin.
    pub(crate) fn of(state: &AppState, surface: Surface) -> Option<Self> {
        if surface != Surface::FrontDoor || state.auth_disabled {
            return None;
        }
        let oauth = Arc::clone(state.oauth.as_ref()?);
        let issuer = discovery::origin(state).filter(|o| o.starts_with("https://"))?;
        Some(Self {
            oauth,
            issuer: issuer.into(),
        })
    }

    /// The address an app connects to, when the front door serves sign-in now.
    /// The same answer on every listener.
    pub(crate) fn sign_in_url(state: &AppState) -> Option<String> {
        #[cfg(all(feature = "acme", unix))]
        if state
            .tls
            .as_ref()
            .is_some_and(|tls| tls.source.state() != crate::certificate_source::TlsState::Serving)
        {
            return None;
        }
        Self::of(state, Surface::FrontDoor).map(|site| site.resource())
    }

    fn resource(&self) -> String {
        format!("{}/mcp", self.issuer)
    }

    fn page(&self, status: StatusCode, view: &View, policy: &str) -> Response {
        let host = self.issuer.strip_prefix("https://").unwrap_or(&self.issuer);
        let digest = <sha2::Sha256 as sha2::Digest>::digest(STYLE.as_bytes());
        let digest = base64::engine::general_purpose::STANDARD.encode(digest);
        let policy = format!(
            "default-src 'none'; style-src 'sha256-{digest}'; form-action {policy}; \
             frame-ancestors 'none'; base-uri 'none'"
        );
        let mut response = (
            status,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            render(host, view),
        )
            .into_response();
        // The policy holds one validated origin: always a legal header value.
        // Without it the page keeps the strict default of `protect`.
        if let Ok(policy) = HeaderValue::try_from(policy) {
            response
                .headers_mut()
                .insert(header::CONTENT_SECURITY_POLICY, policy);
        }
        response
    }

    fn notice(&self, status: StatusCode, view: &View) -> Response {
        self.page(status, view, "'none'")
    }

    fn form(
        &self,
        status: StatusCode,
        pending: &Pending,
        request: String,
        access: Access,
        error: Option<KeyError>,
    ) -> Response {
        let redirect = &pending.redirect;
        let local = redirect.is_local();
        let app = match &pending.client {
            Client::Document(app) => AppIdentity::Verified {
                host: app.host.clone(),
                claimed_name: app.name.clone(),
                hosts_differ: !local && redirect.host() != app.host,
            },
            Client::Registered(app) => AppIdentity::Registered {
                name: app.name.clone(),
            },
        };
        let view = View::Connect(Box::new(Connect {
            request,
            app,
            return_host: redirect.host().to_owned(),
            port: redirect.port().filter(|_| local),
            local,
            access,
            error,
            absolute: Duration::from_secs(ABSOLUTE_TTL),
            idle: Duration::from_secs(IDLE_TTL),
        }));
        // A browser applies `form-action` to the redirect after the POST. CSP
        // cannot name an IPv6 literal; `[::1]` uses the hand-back page.
        let policy = if redirect.needs_hand_back() {
            "'self'".to_owned()
        } else {
            format!("'self' {}", redirect.origin())
        };
        self.page(status, &view, &policy)
    }

    /// Send `answer` back to the app from the page's POST.
    fn hand_back(&self, pending: &Pending, answer: &[(&str, &str)]) -> Response {
        let url = self.answer(pending, answer);
        if pending.redirect.needs_hand_back() {
            return self.notice(StatusCode::OK, &View::HandBack { url });
        }
        see_other(&url)
    }

    fn answer(&self, pending: &Pending, answer: &[(&str, &str)]) -> String {
        pending
            .redirect
            .answer(answer, pending.state.as_deref(), &self.issuer)
    }

    fn too_many(&self, wait: Duration) -> Response {
        let mut response = self.notice(StatusCode::TOO_MANY_REQUESTS, &View::TooMany { wait });
        retry_after(&mut response, wait);
        response
    }
}

fn see_other(url: &str) -> Response {
    // `url` is percent-encoded ASCII.
    HeaderValue::try_from(url).map_or_else(
        |_| StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        |url| (StatusCode::SEE_OTHER, [(header::LOCATION, url)]).into_response(),
    )
}

pub(crate) fn retry_after(response: &mut Response, wait: Duration) {
    let seconds = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0));
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(seconds.max(1)));
}

/// The routes, or none when sign-in is not served here (every path is 404).
pub(crate) fn router(state: &AppState, surface: Surface) -> Router<AppState> {
    let Some(site) = Site::of(state, surface) else {
        return Router::new();
    };
    let issuer = &site.issuer;
    let resource = json!({
        "resource": site.resource(),
        "authorization_servers": [&**issuer],
        "bearer_methods_supported": ["header"],
        "resource_name": "Conspect Control",
        "resource_documentation": format!("{issuer}{}", discovery::DOC_PATH),
    });
    let server = json!({
        "issuer": &**issuer,
        "authorization_endpoint": format!("{issuer}/oauth/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "revocation_endpoint": format!("{issuer}/oauth/revoke"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": AUTH_METHODS,
        "revocation_endpoint_auth_methods_supported": AUTH_METHODS,
        "authorization_response_iss_parameter_supported": true,
        "client_id_metadata_document_supported": true,
    });
    let metadata = |body: serde_json::Value| {
        get(move || async move { discovery::public("application/json", Json(body)) })
    };
    Router::new()
        .route("/oauth/authorize", get(authorize).post(submit))
        .route("/oauth/token", post(token))
        .route("/oauth/revoke", post(revoke))
        .layer(axum::middleware::map_response(protect))
        .route(
            "/.well-known/oauth-protected-resource",
            metadata(resource.clone()),
        )
        .route(RESOURCE_METADATA, metadata(resource))
        .route("/.well-known/oauth-authorization-server", metadata(server))
        .layer(Extension(site))
}

/// Headers every OAuth answer carries.
async fn protect(mut response: Response) -> Response {
    let fixed: [(HeaderName, &'static str); 4] = [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    let headers = response.headers_mut();
    for (name, value) in fixed {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static(
            "default-src 'none'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'",
        ));
    response
}

/// Form or query parameters. A repeated one is an error (OAuth 2.1 section 3).
pub(super) struct Params(Vec<(String, String)>);

impl Params {
    fn parse(encoded: &[u8]) -> Self {
        Self(url::form_urlencoded::parse(encoded).into_owned().collect())
    }

    /// The value of a parameter present exactly once.
    pub(super) fn one(&self, name: &str) -> Option<&str> {
        let mut values = self.0.iter().filter(|(key, _)| key == name);
        let (_, value) = values.next()?;
        values.next().is_none().then_some(value.as_str())
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(key, _)| key == name)
    }

    fn repeated(&self) -> bool {
        let mut seen = std::collections::HashSet::new();
        !self.0.iter().all(|(key, _)| seen.insert(key))
    }

    /// Read a form body; `None` when it is not one, too large or too slow.
    async fn read(headers: &HeaderMap, body: Body) -> Option<Self> {
        let form = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| {
                v.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            });
        if !form {
            return None;
        }
        let bytes = tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, MAX_BODY))
            .await
            .ok()?
            .ok()?;
        Some(Self::parse(&bytes))
    }
}

/// The client's address. Without one, everybody shares a bucket.
fn peer(extensions: &axum::http::Extensions) -> IpAddr {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED), |info| info.0.ip())
}

/// Identify the app and match its redirect. A registered id is never fetched.
async fn identify(
    oauth: &OAuth,
    client_id: &str,
    redirect_uri: &str,
) -> Result<(Client, Redirect), Unverified> {
    let Some(id) = AppId::parse(client_id) else {
        return verify(oauth.fetcher(), client_id, redirect_uri).await;
    };
    let app = oauth
        .app(id)
        .ok_or(Unverified("no registered app has this client_id"))?;
    let redirect = Redirect::matching(redirect_uri, &app.redirect_uris)
        .ok_or(Unverified("redirect_uri is not registered for this app"))?;
    Ok((Client::Registered(app.client(redirect.host())), redirect))
}

/// `GET /oauth/authorize`: verify the app, then show the form.
async fn authorize(
    Extension(site): Extension<Site>,
    RawQuery(query): RawQuery,
    request: Request,
) -> Response {
    if let Some(wait) = site
        .oauth
        .limited(Limit::Authorize, peer(request.extensions()))
    {
        return site.too_many(wait);
    }
    let params = Params::parse(query.unwrap_or_default().as_bytes());
    let verified = match (params.one("client_id"), params.one("redirect_uri")) {
        (Some(client), Some(redirect)) => identify(&site.oauth, client, redirect).await,
        _ => Err(Unverified("client_id or redirect_uri missing or repeated")),
    };
    let (client, redirect) = match verified {
        Ok(verified) => verified,
        Err(Unverified(reason)) => {
            tracing::info!(reason, "MCP sign-in refused: app not verified");
            return site.notice(StatusCode::BAD_REQUEST, &View::Unverified);
        }
    };
    // The app is known: from here every error offers a link back to it. Never a
    // redirect: anyone can host a client document, and the operator has not
    // agreed to anything yet.
    let pending = Pending {
        client,
        redirect,
        challenge: params.one("code_challenge").unwrap_or_default().to_owned(),
        resource: params.one("resource").unwrap_or_default().to_owned(),
        state: params.one("state").map(str::to_owned),
        expires_at: Duration::ZERO,
    };
    let error = if params.repeated() {
        Some("invalid_request")
    } else if params.one("response_type") != Some("code") {
        Some(if params.one("response_type").is_some() {
            "unsupported_response_type"
        } else {
            "invalid_request"
        })
    } else if params.one("code_challenge_method") != Some("S256")
        || !valid_challenge(&pending.challenge)
        || pending.state.as_ref().is_some_and(|s| s.len() > MAX_STATE)
    {
        Some("invalid_request")
    } else if pending.resource != site.resource() {
        Some("invalid_target")
    } else {
        None
    };
    let begun = match error {
        Some(error) => Err(error),
        None => site.oauth.begin(pending.clone()).map_err(error_code),
    };
    match begun {
        Ok(id) => site.form(StatusCode::OK, &pending, id, Access::View, None),
        Err(error) => {
            tracing::info!(error, client = %pending.client.label(), "MCP sign-in refused");
            site.notice(
                StatusCode::BAD_REQUEST,
                &View::NotUsable {
                    return_host: pending.redirect.host().to_owned(),
                    url: site.answer(&pending, &[("error", error)]),
                    server_side: matches!(error, "temporarily_unavailable" | "server_error"),
                },
            )
        }
    }
}

/// The authorization error for an internal refusal.
const fn error_code(error: OAuthError) -> &'static str {
    match error {
        OAuthError::Full | OAuthError::Busy => "temporarily_unavailable",
        OAuthError::Unavailable | OAuthError::Storage | OAuthError::Refused => "server_error",
    }
}

/// Whether the request carries exactly our own `Origin`. `null` is refused.
fn same_origin(headers: &HeaderMap, issuer: &str) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    origins
        .next()
        .is_some_and(|o| o.as_bytes() == issuer.as_bytes())
        && origins.next().is_none()
}

/// `POST /oauth/authorize`: the operator's answer.
async fn submit(
    Extension(site): Extension<Site>,
    State(state): State<AppState>,
    request: Request,
) -> Response {
    let refused = || site.notice(StatusCode::BAD_REQUEST, &View::Refused);
    let (parts, body) = request.into_parts();
    let peer = peer(&parts.extensions);
    if let Some(wait) = site.oauth.limited(Limit::Authorize, peer) {
        return site.too_many(wait);
    }
    if !same_origin(&parts.headers, &site.issuer) {
        return site.notice(StatusCode::FORBIDDEN, &View::Refused);
    }
    let params = Params::read(&parts.headers, body).await;
    let Some(params) = params.filter(|params| !params.repeated()) else {
        return refused();
    };
    let access = match params.one("access") {
        Some("view") => Access::View,
        Some("operate") => Access::Operate,
        _ => return refused(),
    };
    let connect = match params.one("action") {
        Some("connect") => true,
        Some("cancel") => false,
        _ => return refused(),
    };
    let Some(pending) = params.one("request").and_then(|id| site.oauth.take(id)) else {
        return site.notice(StatusCode::BAD_REQUEST, &View::Expired);
    };
    if !connect {
        return site.hand_back(&pending, &[("error", "access_denied")]);
    }
    let again = |access, error| match site.oauth.again(pending.clone()) {
        Ok(id) => site.form(
            StatusCode::UNPROCESSABLE_ENTITY,
            &pending,
            id,
            access,
            Some(error),
        ),
        Err(error) => site.hand_back(&pending, &[("error", error_code(error))]),
    };
    let key = params.one("key").unwrap_or_default().trim();
    if key.is_empty() {
        return again(access, KeyError::NotAccepted);
    }
    if let Some(wait) = site.oauth.limited(Limit::Key, peer) {
        tracing::warn!(%peer, "MCP sign-in: too many key attempts");
        return site.too_many(wait);
    }
    let Ok(principal) = state.api_keys.verify(key) else {
        tracing::warn!(%peer, "MCP sign-in: key not accepted");
        let error = if key.contains('.') {
            KeyError::NotAccepted
        } else {
            KeyError::Incomplete
        };
        return again(access, error);
    };
    if access == Access::Operate && !principal.role.can(Action::Write) {
        return again(Access::View, KeyError::ViewOnly);
    }
    let approved = site
        .oauth
        .parent(&principal.key_id)
        .ok_or(OAuthError::Refused)
        .and_then(|parent| site.oauth.approve(pending.clone(), parent, access));
    match approved {
        Ok(code) => {
            tracing::info!(parent_key_id = %principal.key_id, client = %pending.client.label(),
                "MCP sign-in approved");
            site.hand_back(&pending, &[("code", &code)])
        }
        Err(error) => site.hand_back(&pending, &[("error", error_code(error))]),
    }
}

fn token_error(status: StatusCode, error: &'static str) -> Response {
    (status, Json(json!({"error": error}))).into_response()
}

fn token_failure(error: OAuthError) -> Response {
    tracing::warn!(%error, "MCP sign-in: token request failed");
    let mut response = token_error(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable");
    retry_after(&mut response, STORAGE_RETRY);
    response
}

/// Charge the token limit, read the form and authenticate the caller. A
/// request that fails here has changed nothing but the limits.
async fn token_params(site: &Site, request: Request) -> Result<(Params, Option<Caller>), Response> {
    let (parts, body) = request.into_parts();
    let peer = peer(&parts.extensions);
    if let Some(wait) = site.oauth.limited(Limit::Token, peer) {
        return Err(token_limited(wait));
    }
    let invalid = || token_error(StatusCode::BAD_REQUEST, "invalid_request");
    let params = Params::read(&parts.headers, body)
        .await
        .ok_or_else(invalid)?;
    let caller = if params.repeated() {
        if !credentials::any(&parts.headers, &params) {
            return Err(invalid());
        }
        Err(Refusal::Malformed)
    } else {
        credentials::caller(&site.oauth, &parts.headers, &params)
    };
    let refusal = match caller {
        Ok(caller) => return Ok((params, caller)),
        Err(refusal) => refusal,
    };
    // Only failures are charged, and only failures are ever refused for it: a
    // right secret passes, so nobody can lock an app out.
    let by_app = match refusal {
        Refusal::Client(Some(app)) => {
            tracing::warn!(%peer, client = %app, "MCP sign-in: wrong client secret");
            site.oauth.wrong_secret(app)
        }
        Refusal::Client(None) | Refusal::Malformed => None,
    };
    let by_address = site.oauth.limited(Limit::Secret, peer);
    if let Some(wait) = by_app.max(by_address) {
        return Err(token_limited(wait));
    }
    if refusal == Refusal::Malformed {
        return Err(invalid());
    }
    let mut response = token_error(StatusCode::UNAUTHORIZED, "invalid_client");
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic"));
    Err(response)
}

fn token_limited(wait: Duration) -> Response {
    let mut response = token_error(StatusCode::TOO_MANY_REQUESTS, "temporarily_unavailable");
    retry_after(&mut response, wait);
    response
}

/// Audit the end of a grant. `actor` is who ended it.
pub(crate) fn audit_ended(state: &AppState, actor: &str, id: &str, parent: &str, reason: &str) {
    tracing::info!(
        grant = id,
        parent_key_id = parent,
        reason,
        "connected app ended"
    );
    crate::audit::for_connected_app(parent, || {
        let detail = Some(json!({"reason": reason}));
        state.audit(actor, AuditAction::Delete, APP_KIND, id, detail);
    });
}

/// Audit the grants that [`OAuth::start`] dropped.
pub fn audit_dropped(state: &AppState, dropped: &[Grant]) {
    for grant in dropped {
        audit_grant_ended(state, grant, "expired, or its key is gone or changed");
    }
}

fn audit_grant_ended(state: &AppState, grant: &Grant, reason: &str) {
    let id = grant.id.key_id();
    audit_ended(state, &id, &id, &grant.parent_key_id, reason);
}

/// `POST /oauth/token`.
async fn token(
    Extension(site): Extension<Site>,
    State(state): State<AppState>,
    request: Request,
) -> Response {
    let (params, caller) = match token_params(&site, request).await {
        Ok(accepted) => accepted,
        Err(response) => return response,
    };
    let invalid = || token_error(StatusCode::BAD_REQUEST, "invalid_request");
    let grant_type = params.one("grant_type");
    if !matches!(grant_type, Some("authorization_code" | "refresh_token")) {
        return token_error(
            StatusCode::BAD_REQUEST,
            if grant_type.is_some() {
                "unsupported_grant_type"
            } else {
                "invalid_request"
            },
        );
    }
    let (Some(caller), Some(resource)) = (caller, params.one("resource")) else {
        return invalid();
    };
    if resource != site.resource() {
        return token_error(StatusCode::BAD_REQUEST, "invalid_target");
    }
    let refused = || token_error(StatusCode::BAD_REQUEST, "invalid_grant");
    if grant_type == Some("refresh_token") {
        let Some(token) = params.one("refresh_token") else {
            return invalid();
        };
        return match site.oauth.refresh(token.to_owned(), caller).await {
            Ok(Ok(issued)) => issue(&issued),
            Ok(Err(Refused::Unknown)) => refused(),
            Ok(Err(Refused::Ended {
                grant,
                parent_key_id,
                reason,
            })) => {
                let id = grant.key_id();
                audit_ended(&state, &id, &id, &parent_key_id, reason);
                refused()
            }
            Err(error) => token_failure(error),
        };
    }
    let (Some(code), Some(redirect_uri), Some(verifier)) = (
        params.one("code"),
        params.one("redirect_uri"),
        params.one("code_verifier"),
    ) else {
        return invalid();
    };
    let client_id = caller.client_id();
    let redemption = Redemption {
        code: code.to_owned(),
        caller,
        redirect_uri: redirect_uri.to_owned(),
        verifier: verifier.to_owned(),
        resource: resource.to_owned(),
    };
    match site.oauth.redeem(redemption).await {
        Ok(Ok(issued)) => {
            let parent = &issued.parent_key_id;
            let detail = json!({"client": client_id, "access": issued.scope});
            crate::audit::for_connected_app(parent, || {
                let id = issued.grant.key_id();
                state.audit(parent, AuditAction::Create, APP_KIND, &id, Some(detail));
            });
            issue(&issued)
        }
        Ok(Err(CodeRefused::Invalid)) => refused(),
        Ok(Err(CodeRefused::Reused(grant))) => {
            audit_grant_ended(&state, &grant, "authorization code reused");
            refused()
        }
        Err(error) => token_failure(error),
    }
}

fn issue(issued: &Issued) -> Response {
    Json(json!({
        "access_token": issued.access,
        "token_type": "Bearer",
        "expires_in": issued.expires_in,
        "refresh_token": issued.refresh,
        "scope": issued.scope,
    }))
    .into_response()
}

/// `POST /oauth/revoke` (RFC 7009). An unknown token is a success.
async fn revoke(
    Extension(site): Extension<Site>,
    State(state): State<AppState>,
    request: Request,
) -> Response {
    let (params, caller) = match token_params(&site, request).await {
        Ok(accepted) => accepted,
        Err(response) => return response,
    };
    let (Some(token), Some(caller)) = (params.one("token"), caller) else {
        return token_error(StatusCode::BAD_REQUEST, "invalid_request");
    };
    match site.oauth.revoke_token(token.to_owned(), caller).await {
        Ok(gone) => {
            if let Some(grant) = gone {
                audit_grant_ended(&state, &grant, "signed out by the app");
            }
            StatusCode::OK.into_response()
        }
        Err(error) => token_failure(error),
    }
}
