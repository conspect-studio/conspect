//! MCP transport and control policy through the production router.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::needless_pass_by_value
)]

mod support;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use multiview_control::{command_bus, AppState, InMemoryRepository, LayoutInput, Repository};
use multiview_engine::EnginePublisher;
use serde_json::{json, Value};
use support::{body_json, seeded_keys, send, ADMIN_TOKEN, SCOPED_TOKEN, VIEWER_TOKEN};

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";

fn app(disabled: bool) -> axum::Router {
    app_with_network(
        disabled,
        json!({"public_host":"control.example","mode":"direct","https_port":443,"tcp_port":8443}),
    )
}

fn app_with_network(disabled: bool, network: Value) -> axum::Router {
    let repo = InMemoryRepository::new();
    repo.create_layout(
        "wall",
        LayoutInput {
            name: "Wall".into(),
            body: json!({}),
        },
    )
    .unwrap();
    repo.create_layout(
        "scoped-layout",
        LayoutInput {
            name: "Scoped".into(),
            body: json!({"hidden":"not-for-mcp"}),
        },
    )
    .unwrap();
    multiview_control::router(
        AppState::new(
            Arc::new(EnginePublisher::new(64)),
            command_bus(4).0,
            Arc::new(repo),
            Arc::new(seeded_keys()),
        )
        .with_base_document(json!({"network":network}))
        .with_auth_disabled(disabled),
    )
}

fn rpc(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
}

fn post(body: Value, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::post("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn modern(method: &str, mut params: Value) -> Request<Body> {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientInfo":{"name":"test","version":"1"},
        "io.modelcontextprotocol/clientCapabilities":{}
    });
    let name = params
        .get("name")
        .or_else(|| params.get("uri"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut req = post(rpc(method, params), Some(VIEWER_TOKEN));
    req.headers_mut()
        .insert("mcp-protocol-version", MODERN.parse().unwrap());
    req.headers_mut()
        .insert("mcp-method", method.parse().unwrap());
    if let Some(name) = name {
        req.headers_mut().insert("mcp-name", name.parse().unwrap());
    }
    req
}

fn legacy(method: &str, params: Value, token: &str) -> Request<Body> {
    let mut req = post(rpc(method, params), Some(token));
    req.headers_mut()
        .insert("mcp-protocol-version", LEGACY.parse().unwrap());
    req
}

#[tokio::test]
async fn serves_both_protocol_eras() {
    let app = app(false);
    let discover = send(&app, modern("server/discover", json!({}))).await;
    assert_eq!(discover.status(), StatusCode::OK);
    let discover = body_json(discover).await;
    assert_eq!(discover["result"]["resultType"], "complete");
    assert_eq!(
        discover["result"]["supportedVersions"],
        json!([MODERN, LEGACY])
    );
    let init = send(&app, post(rpc("initialize", json!({"protocolVersion":LEGACY,"clientInfo":{"name":"test","version":"1"},"capabilities":{}})), Some(VIEWER_TOKEN))).await;
    assert!(init.headers().get("mcp-session-id").is_none());
    let init = body_json(init).await;
    assert_eq!(init["result"]["protocolVersion"], LEGACY);
    let mut ready = legacy("notifications/initialized", json!({}), VIEWER_TOKEN);
    *ready.body_mut() = Body::from(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    assert_eq!(send(&app, ready).await.status(), StatusCode::ACCEPTED);
    let list = body_json(send(&app, legacy("tools/list", json!({}), VIEWER_TOKEN)).await).await;
    assert_eq!(list["result"]["tools"][0]["name"], "search_operations");
    assert!(list["result"].get("resultType").is_none());
}

#[tokio::test]
async fn discovery_ignores_proxy_and_host_headers() {
    let app = app(false);
    let get = |path| {
        Request::get(path)
            .header(header::HOST, "wrong.example")
            .header("x-forwarded-host", "also-wrong.example")
            .header("x-forwarded-proto", "http")
            .body(Body::empty())
            .unwrap()
    };
    let card = send(&app, get("/mcp/server-card")).await;
    assert_eq!(
        card.headers()[header::CONTENT_TYPE],
        "application/mcp-server-card+json"
    );
    assert_eq!(
        body_json(card).await["remotes"][0]["url"],
        "https://control.example:8443/mcp"
    );
    let catalog = send(&app, get("/.well-known/api-catalog")).await;
    assert!(catalog.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .contains("rfc9727"));
    assert_eq!(
        body_json(catalog).await["linkset"][0]["item"][0]["href"],
        "https://control.example:8443/mcp"
    );
    let ai = send(&app, get("/.well-known/ai-catalog.json")).await;
    assert_eq!(
        body_json(ai).await["entries"][0]["url"],
        "https://control.example:8443/mcp/server-card"
    );
}

#[tokio::test]
async fn bearer_origin_and_rpc_metadata_fail_closed() {
    let app_on = app(false);
    let mut no_auth = modern("tools/list", json!({}));
    no_auth.headers_mut().remove(header::AUTHORIZATION);
    no_auth
        .headers_mut()
        .insert(header::COOKIE, "token=irrelevant".parse().unwrap());
    assert_eq!(
        send(&app_on, no_auth).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&app(true), modern("tools/list", json!({})))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let mut bad_origin = modern("tools/list", json!({}));
    bad_origin
        .headers_mut()
        .insert(header::ORIGIN, "https://wrong.example".parse().unwrap());
    assert_eq!(
        send(&app_on, bad_origin).await.status(),
        StatusCode::FORBIDDEN
    );
    let mut wrong_method = modern("tools/list", json!({}));
    wrong_method
        .headers_mut()
        .insert("mcp-method", "tools/call".parse().unwrap());
    let rejected = send(&app_on, wrong_method).await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(rejected).await["error"]["code"], -32020);
}

#[tokio::test]
async fn invokes_only_reviewed_operations_with_rest_authority() {
    let app = app(false);
    let call = |args, token| {
        legacy(
            "tools/call",
            json!({"name":"invoke_operation", "arguments":args}),
            token,
        )
    };
    let layout = body_json(
        send(
            &app,
            call(json!({"operation":"layout_get","id":"wall"}), VIEWER_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(layout["result"]["structuredContent"]["body"]["id"], "wall");
    assert!(layout["result"]["structuredContent"]
        .get("requestId")
        .is_none());
    for args in [
        json!({"operation":"cloudflare_credentials"}),
        json!({"operation":"layout_get","id":"../licence"}),
        json!({"operation":"layout_get","id":"wall","headers":{"cookie":"x"}}),
        json!({"operation":"source_start","id":"source"}),
    ] {
        let result = body_json(send(&app, call(args, ADMIN_TOKEN)).await).await;
        assert_eq!(result["result"]["isError"], true, "{result}");
    }
    let denied = body_json(
        send(
            &app,
            call(
                json!({"operation":"source_start","id":"source","confirm":true}),
                VIEWER_TOKEN,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(denied["result"]["structuredContent"]["status"], 403);
    assert!(denied["result"]["structuredContent"]["requestId"]
        .as_str()
        .is_some_and(|v| !v.is_empty()));
}

#[tokio::test]
async fn scoped_lists_and_skill_manifest() {
    let app = app(false);
    let call = |args, token| {
        legacy(
            "tools/call",
            json!({"name":"invoke_operation","arguments":args}),
            token,
        )
    };
    let page = body_json(
        send(
            &app,
            call(json!({"operation":"layout_list","limit":1}), SCOPED_TOKEN),
        )
        .await,
    )
    .await;
    let page = &page["result"]["structuredContent"];
    assert_eq!(
        page["body"],
        json!([{"id":"scoped-layout","name":"Scoped"}])
    );
    assert!(page.get("nextOffset").is_none());
    let denied = body_json(
        send(
            &app,
            call(json!({"operation":"layout_get","id":"wall"}), SCOPED_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(denied["result"]["structuredContent"]["status"], 403);
    let list = body_json(send(&app, modern("skills/list", json!({}))).await).await;
    assert_eq!(list["result"]["ttlMs"], 0);
    assert_eq!(list["result"]["cacheScope"], "private");
    let skill = &list["result"]["skills"][0];
    let read =
        body_json(send(&app, modern("resources/read", json!({"uri":skill["uri"]}))).await).await;
    let text = read["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(skill["resources"][0]["size"], text.len());
    let frontmatter = text
        .strip_prefix("---\n")
        .unwrap()
        .split_once("\n---\n")
        .unwrap()
        .0;
    let fields: serde_json::Map<String, Value> = frontmatter
        .lines()
        .map(|line| {
            let (key, value) = line.split_once(": ").unwrap();
            (key.to_owned(), json!(value))
        })
        .collect();
    assert_eq!(skill["frontmatter"], Value::Object(fields));
}

#[tokio::test]
async fn discovery_tcp_authorities_and_proxy_mode() {
    for (network, expected) in [
        (
            json!({"mode":"direct","public_host":"2001:db8::1","https_port":443,"tcp_port":8443}),
            "https://[2001:db8::1]:8443/mcp",
        ),
        (
            json!({"mode":"direct","public_host":"[2001:db8::1]","https_port":8443}),
            "https://[2001:db8::1]:8443/mcp",
        ),
        (
            json!({"mode":"behind_proxy","public_host":"proxy.example","https_port":8443,"proxy_listen":"[::1]:9443"}),
            "https://proxy.example/mcp",
        ),
        (
            json!({"mode":"direct","public_host":"missing-port.example"}),
            "{origin}/mcp",
        ),
        (
            json!({"mode":"direct","public_host":"bad.example:443","https_port":443}),
            "{origin}/mcp",
        ),
    ] {
        let app = app_with_network(false, network);
        let response = send(
            &app,
            Request::get("/mcp/server-card")
                .header("x-forwarded-host", "attacker.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(body_json(response).await["remotes"][0]["url"], expected);
    }
}

#[tokio::test]
async fn missing_modern_resource_uses_invalid_params_with_uri() {
    let app = app(false);
    let uri = "conspect://missing";
    let response = body_json(send(&app, modern("resources/read", json!({"uri":uri}))).await).await;
    assert_eq!(response["error"]["code"], -32602);
    assert_eq!(response["error"]["data"]["uri"], uri);
    let response = body_json(
        send(
            &app,
            legacy("resources/read", json!({"uri":uri}), VIEWER_TOKEN),
        )
        .await,
    )
    .await;
    assert_eq!(response["error"]["code"], -32002);
}
