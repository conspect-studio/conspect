//! Public pre-connection metadata and static resources. Never derive a bearer
//! destination from a request header or the remotely editable Running view.

use std::{fmt::Write as _, net::Ipv6Addr};

use axum::http::{header, uri::Authority};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::AppState;

use super::{DESCRIPTION, NAME, TITLE, VERSION, VERSIONS};

const API_CATALOG: &str = "/.well-known/api-catalog";
const AI_CATALOG: &str = "/.well-known/ai-catalog.json";
const CARD: &str = "/mcp/server-card";
pub(crate) const DOC_PATH: &str = "/mcp/docs";
const SKILL_PATH: &str = "/mcp/skills/conspect-control/SKILL.md";
const DOC_URI: &str = "conspect://mcp/docs";
pub(super) const SKILL_URI: &str = "skill://conspect-control/SKILL.md";
const SKILL_NAME: &str = "conspect-control";
const SKILL_DESCRIPTION: &str =
    "Inspect, plan and operate an existing Conspect control plane safely over MCP.";
const DOC: &str = include_str!("../../../../docs/runbooks/conspect-mcp.md");
const SKILL: &str = include_str!("../../../../docs/skills/conspect-control/SKILL.md");
const MARKDOWN: &str = "text/markdown; charset=utf-8";
const CARD_TYPE: &str = "application/mcp-server-card+json";

pub(crate) fn origin(state: &AppState) -> Option<String> {
    let network = state
        .base_document
        .as_deref()
        .and_then(|v| v.get("network"));
    let network_host = network
        .and_then(|n| n.get("public_host"))
        .and_then(Value::as_str);
    let (scheme, host, port) = if let Some(host) = network_host {
        // Behind-proxy mode's documented external TCP listener is HTTPS 443;
        // https_port is UDP/QUIC and proxy_listen is an internal listener.
        let port = match network.and_then(|n| n.get("mode")).and_then(Value::as_str) {
            Some("behind_proxy") => 443,
            Some("direct") | None => {
                let network = network?;
                let configured = network
                    .get("tcp_port")
                    .filter(|v| !v.is_null())
                    .or_else(|| network.get("https_port"))?;
                u16::try_from(configured.as_u64()?)
                    .ok()
                    .filter(|p| *p != 0)?
            }
            _ => return None,
        };
        ("https", host, (port != 443).then_some(port))
    } else {
        (
            state.public_scheme.as_deref().unwrap_or("https"),
            state.public_host.as_deref()?,
            None,
        )
    };
    if !matches!(scheme, "http" | "https") || host.contains('@') {
        return None;
    }
    // Startup config stores a host, not an authority. Bracket either bare or
    // already-bracketed IPv6 literals exactly once; reject an embedded port.
    let literal = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let host = if let Ok(ip) = literal.parse::<Ipv6Addr>() {
        format!("[{ip}]")
    } else {
        let authority: Authority = host.parse().ok()?;
        if authority.host() != host
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        {
            return None;
        }
        host.to_owned()
    };
    let host = host.to_ascii_lowercase();
    // Never advertise HTTP for a remote credential. It is a loopback-only option.
    if scheme == "http" && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
        return None;
    }
    let port = port.map_or_else(String::new, |p| format!(":{p}"));
    Some(format!("{scheme}://{host}{port}"))
}

pub(crate) fn public(media: &'static str, body: impl IntoResponse) -> Response {
    (
        [
            (header::CONTENT_TYPE, media),
            (header::CACHE_CONTROL, "public, max-age=300"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

pub(super) fn router(state: &AppState, sign_in: bool) -> Router<AppState> {
    let base = origin(state);
    let prefix = base.as_deref().unwrap_or_default();
    let docs_url = format!("{prefix}{DOC_PATH}");
    let card_url = format!("{prefix}{CARD}");
    let api = json!({"linkset":[
        {"anchor":format!("{prefix}{API_CATALOG}"), "item":[{"href":format!("{prefix}/mcp"),"title":TITLE}, {"href":format!("{prefix}/api/v1"),"title":"Conspect REST API"}]},
        {"anchor":format!("{prefix}/mcp"),"service-desc":[{"href":card_url,"type":CARD_TYPE}],"service-doc":[{"href":docs_url,"type":"text/markdown"}]},
        {"anchor":format!("{prefix}/api/v1"),"service-desc":[{"href":format!("{prefix}/api/v1/openapi.json"),"type":"application/json"}],"service-doc":[{"href":format!("{prefix}/docs"),"type":"text/html"}]}
    ]});
    let credential = if sign_in {
        "Not needed by a client that supports browser sign-in: it connects without a header and \
         the server's 401 starts the sign-in. For any other client, an existing least-privilege \
         Conspect bearer credential"
    } else {
        "Existing least-privilege Conspect bearer credential"
    };
    let mut remote = match json!({"type":"streamable-http", "supportedProtocolVersions":VERSIONS,
        "url":format!("{}/mcp", base.as_deref().unwrap_or("{origin}")),
        "headers":[{"name":"Authorization","isRequired":!sign_in,"isSecret":true,"value":"Bearer {token}",
            "variables":{"token":{"isRequired":!sign_in,"isSecret":true,"description":credential}}}]
    }) {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    if base.is_none() {
        remote.insert(("variables").to_owned(), json!({"origin":{"isRequired":true,"description":"Trusted HTTPS origin of this Conspect server, without trailing slash"}}));
    }
    let mut card = match json!({"$schema":"https://static.modelcontextprotocol.io/schemas/v1/server-card.schema.json",
        "name":NAME,"title":TITLE,"description":DESCRIPTION,"version":VERSION,"remotes":[remote]})
    {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    if base.is_some() {
        card.insert(("websiteUrl").to_owned(), json!(docs_url));
    }
    // Draft AI Catalog wants an absolute URL or an inline card. When no public
    // origin is configured, embed the templated card rather than trusting Host.
    let identifier = "urn:air:conspect-studio.com:mcp:control";
    let entry = if base.is_some() {
        json!({"identifier":identifier,"type":CARD_TYPE,"url":card_url})
    } else {
        json!({"identifier":identifier,"type":CARD_TYPE,"data":card})
    };
    let ai = json!({"specVersion":"1.0","entries":[entry]});
    Router::new()
        .route(
            API_CATALOG,
            get(move || async move {
                public(
                    "application/linkset+json; profile=\"https://www.rfc-editor.org/info/rfc9727\"",
                    Json(api),
                )
            }),
        )
        .route(
            AI_CATALOG,
            get(move || async move { public("application/ai-catalog+json", Json(ai)) }),
        )
        .route(
            CARD,
            get(move || async move { public(CARD_TYPE, Json(card)) }),
        )
        .route(DOC_PATH, get(|| async { public(MARKDOWN, DOC) }))
        .route(SKILL_PATH, get(|| async { public(MARKDOWN, SKILL) }))
}

pub(super) fn resources() -> Value {
    json!({"resources":[
        {"uri":DOC_URI,"name":"conspect-mcp","description":"Connection and safe operation guide","mimeType":"text/markdown"},
        {"uri":SKILL_URI,"name":SKILL_NAME,"description":SKILL_DESCRIPTION,"mimeType":"text/markdown"}
    ]})
}

pub(super) fn read(uri: Option<&str>) -> Option<Value> {
    let uri = uri?;
    let text = match uri {
        DOC_URI => DOC,
        SKILL_URI => SKILL,
        _ => return None,
    };
    Some(json!({"contents":[{"uri":uri,"mimeType":"text/markdown","text":text}]}))
}

pub(super) fn skill() -> Value {
    let mut digest = String::from("sha256:");
    for byte in Sha256::digest(SKILL.as_bytes()) {
        let _ = write!(digest, "{byte:02x}");
    }
    json!({"uri":SKILL_URI,"frontmatter":{"name":SKILL_NAME,"description":SKILL_DESCRIPTION},
        "resources":[{"uri":SKILL_URI,"digest":digest,"size":SKILL.len()}]})
}
