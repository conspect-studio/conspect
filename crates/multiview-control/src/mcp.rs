//! Stateless Streamable HTTP transport; only the reviewed operations in
//! `operations` can reach the control router. No client-selected URL or service identity.

pub(crate) mod discovery;
mod operations;

use std::time::Duration;

use axum::body::{to_bytes, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Extension, Json, Router};
use base64::Engine as _;
use serde_json::{json, Value};

use crate::oauth::http::{Site, RESOURCE_METADATA};
use crate::{auth::Principal, limits, routes, AppState, Surface};

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";
const VERSIONS: [&str; 2] = [MODERN, LEGACY];
const NAME: &str = "com.conspect-studio/control";
const TITLE: &str = "Conspect Control";
const DESCRIPTION: &str = "Inspect and operate Conspect with the caller's existing control grants.";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const INSTRUCTIONS: &str = "Read skill://conspect-control/SKILL.md. Search and describe operations, then invoke as needed. Obtain operator approval before confirmed writes.";
const MAX_REQUEST: usize = 64 * 1024;
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
const PROTOCOL: &str = "mcp-protocol-version";
const VERSION_META: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const CLIENT_CAPS: &str = "io.modelcontextprotocol/clientCapabilities";

/// The resolved principal of a connected app (#1072), handed to the in-process
/// REST call in place of its token. Only this module can make one, and only
/// [`routes::authenticate`] honours it.
#[derive(Clone)]
pub(crate) struct ConnectedApp(Principal);

impl ConnectedApp {
    pub(crate) fn principal(&self) -> &Principal {
        &self.0
    }
}

/// How the caller's authority reaches the REST router.
enum Caller<'a> {
    /// The caller's own `Authorization` header.
    Bearer(&'a str),
    /// A connected app. Its token goes no further than this module.
    App(ConnectedApp),
}

pub(super) fn router(
    state: &AppState,
    api: Router<AppState>,
    surface: Surface,
) -> Router<AppState> {
    let site = Site::of(state, surface);
    let control: Router = Router::new()
        .nest(
            "/api/v1",
            api.layer(axum::middleware::from_fn(crate::audit::correlate)),
        )
        .with_state(state.clone());
    let endpoint = Router::new()
        .route("/mcp", any(endpoint))
        .layer(Extension(control))
        .layer(Extension(site.clone()));
    let endpoint = if state.limiters.is_enabled() {
        endpoint.layer(axum::middleware::from_fn_with_state(
            limits::PerKeyLimitState {
                limiters: state.limiters.clone(),
                api_keys: state.api_keys.clone(),
            },
            limits::per_api_key_rate_limit,
        ))
    } else {
        endpoint
    };
    endpoint.merge(discovery::router(state, site.is_some()))
}

async fn endpoint(
    State(state): State<AppState>,
    Extension(control): Extension<Router>,
    Extension(site): Extension<Option<Site>>,
    request: Request,
) -> Response {
    let mut response = handle(state, control, site.as_ref(), request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// The caller's principal, or the refusal to answer with.
async fn identify<'a>(
    state: &AppState,
    site: Option<&Site>,
    parts: &'a axum::http::request::Parts,
) -> Result<(Principal, Caller<'a>), Response> {
    let Some(auth) = unique_header(&parts.headers, header::AUTHORIZATION.as_str()) else {
        return Err(unauthorized(site, false));
    };
    if let Ok((principal, _)) = routes::authenticate(parts, state) {
        return Ok((principal, Caller::Bearer(auth)));
    }
    let token = auth
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim());
    let (Some(site), Some(token)) = (site, token) else {
        return Err(unauthorized(site, true));
    };
    let accepted = match site.oauth.accept(token).await {
        Ok(accepted) => accepted.ok_or_else(|| unauthorized(Some(site), true))?,
        Err(error) => {
            tracing::warn!(%error, "MCP: connected-app token could not be checked");
            let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
            crate::oauth::http::retry_after(&mut response, crate::oauth::http::STORAGE_RETRY);
            return Err(response);
        }
    };
    let principal = accepted.principal;
    // The per-key middleware knows only the key store; the grant has its own
    // bucket, under its own id.
    if let Some(limited) = state.limiters.per_key_refusal(&principal.key_id) {
        return Err(limited);
    }
    Ok((principal.clone(), Caller::App(ConnectedApp(principal))))
}

async fn handle(
    state: AppState,
    control: Router,
    site: Option<&Site>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    if headers.contains_key(header::ORIGIN)
        && (unique_header(headers, header::ORIGIN.as_str()).is_none()
            || unique_header(headers, header::ORIGIN.as_str())
                != discovery::origin(&state).as_deref())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if parts.method != Method::POST {
        return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response();
    }
    // The REST trusted-network mode deliberately maps every caller to local admin.
    // That behavior must never be inherited by the remote MCP endpoint.
    if state.auth_disabled {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP requires control-plane authentication",
        )
            .into_response();
    }
    let (principal, caller) = match identify(&state, site, &parts).await {
        Ok(identified) => identified,
        Err(refusal) => return refusal,
    };
    if !unique_header(headers, header::CONTENT_TYPE.as_str())
        .and_then(|s| s.split(';').next())
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let bytes = match tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, MAX_REQUEST)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    dispatch(&control, headers, &caller, &principal, bytes).await
}

/// 401. Where sign-in is served the challenge names its metadata (RFC 9728).
fn unauthorized(site: Option<&Site>, presented: bool) -> Response {
    let challenge = site.map_or_else(
        || "Bearer".to_owned(),
        |site| {
            let error = if presented {
                "error=\"invalid_token\", "
            } else {
                ""
            };
            format!(
                "Bearer {error}resource_metadata=\"{}{RESOURCE_METADATA}\"",
                site.issuer
            )
        },
    );
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge)],
    )
        .into_response()
}

fn unique_header<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    let mut values = headers.get_all(key).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn error(status: StatusCode, id: &Value, code: i32, message: &str) -> Response {
    (
        status,
        Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})),
    )
        .into_response()
}

fn unsupported(id: &Value, requested: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"jsonrpc":"2.0","id":id,"error":{
        "code":-32022,"message":"Unsupported protocol version","data":{"supported":VERSIONS,"requested":requested}
    }}))).into_response()
}

fn accepts_json(headers: &HeaderMap) -> bool {
    // The server only emits JSON. A client that accepts just JSON can therefore
    // interoperate as well; an explicit q=0 at higher specificity still wins.
    if !headers.contains_key(header::ACCEPT) {
        return true;
    }
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|entry| {
            let mut fields = entry.split(';').map(str::trim);
            let specificity = match fields.next()?.to_ascii_lowercase().as_str() {
                "application/json" => 2,
                "application/*" => 1,
                "*/*" => 0,
                _ => return None,
            };
            let accepts = fields
                .find_map(|field| {
                    let (key, value) = field.split_once('=')?;
                    key.trim().eq_ignore_ascii_case("q").then(|| {
                        value
                            .trim()
                            .parse::<f32>()
                            .is_ok_and(|q| q > 0.0 && q <= 1.0)
                    })
                })
                .unwrap_or(true);
            Some((specificity, accepts))
        })
        .max()
        .is_some_and(|(_, accepts)| accepts)
}

fn name_matches(headers: &HeaderMap, expected: Option<&str>) -> bool {
    let Some((raw, expected)) = unique_header(headers, "mcp-name").zip(expected) else {
        return false;
    };
    if let Some(encoded) = raw
        .strip_prefix("=?base64?")
        .and_then(|s| s.strip_suffix("?="))
    {
        return base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .is_ok_and(|bytes| bytes == expected.as_bytes());
    }
    raw == raw.trim() && raw.bytes().all(|b| matches!(b, b'\t' | b' '..=b'~')) && raw == expected
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Era {
    Modern,
    Legacy,
}

enum Validation {
    Mismatch,
    Unsupported,
}

fn era(headers: &HeaderMap, method: &str, params: &Value, id: &Value) -> Result<Era, Validation> {
    let header = unique_header(headers, PROTOCOL);
    let body_version = params
        .get("_meta")
        .and_then(|v| v.get(VERSION_META))
        .and_then(Value::as_str);
    let modern = body_version.is_some()
        || headers.contains_key("mcp-method")
        || method == "server/discover"
        || header == Some(MODERN);
    let initial = method == "initialize";
    if headers.contains_key(PROTOCOL) && header.is_none() {
        return Err(Validation::Mismatch);
    }
    if let Some(version) = header {
        // Compare metadata first; even an unsupported value cannot disagree with the body.
        if modern && body_version != Some(version) {
            return Err(Validation::Mismatch);
        }
        if !VERSIONS.contains(&version) {
            return Err(Validation::Unsupported);
        }
    }
    if modern {
        if header != Some(MODERN)
            || unique_header(headers, "mcp-method") != Some(method)
            || id.is_null()
        {
            return Err(Validation::Mismatch);
        }
        let name = match method {
            "tools/call" | "prompts/get" => Some("name"),
            "resources/read" => Some("uri"),
            _ => None,
        };
        if name.is_some_and(|key| !name_matches(headers, params[key].as_str())) {
            return Err(Validation::Mismatch);
        }
        Ok(Era::Modern)
    } else if initial || header == Some(LEGACY) {
        Ok(Era::Legacy)
    } else {
        Err(Validation::Mismatch)
    }
}

fn client_info_valid(value: &Value) -> bool {
    value["name"].as_str().is_some_and(|v| !v.is_empty())
        && value["version"].as_str().is_some_and(|v| !v.is_empty())
}

#[expect(
    clippy::too_many_lines,
    reason = "keep the dispatch table and strict envelope validation together"
)]
async fn dispatch(
    control: &Router,
    headers: &HeaderMap,
    caller: &Caller<'_>,
    principal: &Principal,
    body: Bytes,
) -> Response {
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return error(StatusCode::BAD_REQUEST, &Value::Null, -32700, "Parse error");
    };
    let id = msg.get("id").unwrap_or(&Value::Null);
    let Some(method) = msg.get("method").and_then(Value::as_str).filter(|&s| {
        msg.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && !s.is_empty()
            && (id.is_i64() || id.is_u64() || id.is_string() || msg.get("id").is_none())
    }) else {
        return error(
            StatusCode::BAD_REQUEST,
            &Value::Null,
            -32600,
            "Invalid request",
        );
    };
    let empty = json!({});
    let params = msg.get("params").unwrap_or(&empty);
    if !params.is_object() {
        return error(
            StatusCode::BAD_REQUEST,
            id,
            -32602,
            "Invalid request parameters",
        );
    }
    let era = match era(headers, method, params, id) {
        Ok(era) => era,
        Err(Validation::Mismatch) => {
            return error(
                StatusCode::BAD_REQUEST,
                id,
                -32020,
                "Missing or mismatched MCP request headers",
            )
        }
        Err(Validation::Unsupported) => {
            return unsupported(id, unique_header(headers, PROTOCOL).unwrap_or_default())
        }
    };
    if id.is_null() {
        return if era == Era::Legacy
            && matches!(
                method,
                "notifications/initialized" | "notifications/cancelled"
            ) {
            StatusCode::ACCEPTED.into_response()
        } else {
            StatusCode::BAD_REQUEST.into_response()
        };
    }
    if !accepts_json(headers) {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }
    if era == Era::Modern
        && (!params
            .get("_meta")
            .and_then(|v| v.get(CLIENT_INFO))
            .is_some_and(client_info_valid)
            || !params
                .get("_meta")
                .and_then(|v| v.get(CLIENT_CAPS))
                .is_some_and(Value::is_object))
    {
        return error(
            StatusCode::BAD_REQUEST,
            id,
            -32602,
            "Missing or invalid MCP client metadata",
        );
    }
    let capabilities = || json!({"tools":{},"resources":{}});
    let info = || json!({"name":NAME,"title":TITLE,"version":VERSION});
    let mut result = match method {
        "server/discover" if era == Era::Modern => {
            let capabilities = json!({"tools":{},"resources":{},"extensions":{"io.modelcontextprotocol/skills":{}}});
            json!({"supportedVersions":VERSIONS,"capabilities":capabilities,"instructions":INSTRUCTIONS})
        }
        "skills/list" if era == Era::Modern => json!({"skills":[discovery::skill()]}),
        "skills/get" if era == Era::Modern => {
            if params["uri"] != discovery::SKILL_URI {
                return error(StatusCode::OK, id, -32002, "Skill not found");
            }
            json!({"skill":discovery::skill()})
        }
        "initialize" if era == Era::Legacy => {
            if !params["protocolVersion"].is_string()
                || !client_info_valid(&params["clientInfo"])
                || !params["capabilities"].is_object()
            {
                return error(
                    StatusCode::BAD_REQUEST,
                    id,
                    -32602,
                    "Invalid initialize parameters",
                );
            }
            json!({"protocolVersion":LEGACY,"capabilities":capabilities(),"serverInfo":info(),"instructions":INSTRUCTIONS})
        }
        "ping" => json!({}),
        "tools/list" => operations::list(),
        "tools/call" => match operations::call(control, caller, principal, params).await {
            Some(result) => result,
            None => {
                return error(
                    StatusCode::BAD_REQUEST,
                    id,
                    -32602,
                    "Unknown tool or invalid call",
                )
            }
        },
        "resources/list" => discovery::resources(),
        "resources/templates/list" => json!({"resourceTemplates":[]}),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str);
            let Some(resource) = discovery::read(uri) else {
                return resource_not_found(era, id, uri);
            };
            resource
        }
        _ => {
            return error(
                if era == Era::Modern {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                },
                id,
                -32601,
                "Method not found",
            )
        }
    };
    if let Some(result) = result.as_object_mut().filter(|_| era == Era::Modern) {
        if matches!(
            method,
            "server/discover"
                | "tools/list"
                | "resources/list"
                | "resources/templates/list"
                | "resources/read"
                | "skills/list"
                | "skills/get"
        ) {
            result.insert(("ttlMs").to_owned(), json!(0));
            result.insert(("cacheScope").to_owned(), json!("private"));
        }
        result.insert(("resultType").to_owned(), json!("complete"));
        result.insert(
            ("_meta").to_owned(),
            json!({"io.modelcontextprotocol/serverInfo":info()}),
        );
    }
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}

fn resource_not_found(era: Era, id: &Value, uri: Option<&str>) -> Response {
    if era == Era::Legacy {
        return error(StatusCode::OK, id, -32002, "Resource not found");
    }
    Json(json!({"jsonrpc":"2.0","id":id,"error":{
        "code":-32602,"message":"Resource not found","data":{"uri":uri}
    }}))
    .into_response()
}
