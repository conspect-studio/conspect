//! Browser ICE authorization and non-cacheable credential delivery.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
use axum::{body::Body, http::Request};
use multiview_control::{browser_ice::BrowserIce, command_bus, AppState, InMemoryRepository};
use multiview_engine::EnginePublisher;
use std::sync::Arc;
mod support;
use support::{body_json, seeded_keys, send, ADMIN_TOKEN, SCOPED_TOKEN, VIEWER_TOKEN};

fn router(urls: Option<&str>, secret: Option<&str>) -> axum::Router {
    router_with_auth(urls, secret, false)
}
fn router_with_auth(urls: Option<&str>, secret: Option<&str>, disabled: bool) -> axum::Router {
    let (tx, _rx) = command_bus(4);
    let mut state = AppState::new(
        Arc::new(EnginePublisher::new(64)),
        tx,
        Arc::new(InMemoryRepository::new()),
        Arc::new(seeded_keys()),
    );
    state.auth_disabled = disabled;
    state.browser_ice = Arc::new(BrowserIce::from_values(
        urls.map(str::to_owned),
        secret.map(str::to_owned),
    ));
    multiview_control::router(state)
}
fn request(path: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    builder.body(Body::empty()).unwrap()
}
#[tokio::test]
async fn auth_precedes_unavailable_provider() {
    let app = router(Some("bad"), Some("fixture-secret"));
    let input = "/api/v1/preview/inputs/other/ice-config";
    for (token, status) in [
        (None, 401),
        (Some(VIEWER_TOKEN), 403),
        (Some(SCOPED_TOKEN), 403),
        (Some(ADMIN_TOKEN), 503),
    ] {
        let response = send(&app, request(input, token)).await;
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .map(|v| v.to_str().unwrap()),
            Some("no-store")
        );
    }
    assert_eq!(
        send(
            &app,
            request("/api/v1/preview/program/ice-config", Some(SCOPED_TOKEN))
        )
        .await
        .status(),
        403
    );
}
#[tokio::test]
async fn empty_relay_and_rate_bounds() {
    let empty = router(None, None);
    let path = "/api/v1/preview/inputs/scoped-layout/ice-config";
    let response = send(&empty, request(path, Some(SCOPED_TOKEN))).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        body_json(response).await["iceServers"],
        serde_json::json!([])
    );
    let app = router(
        Some("turns:relay.example:443?transport=tcp"),
        Some("fixture-secret"),
    );
    for _ in 0..5 {
        let response = send(&app, request(path, Some(ADMIN_TOKEN))).await;
        assert_eq!(response.status(), 200);
        let body = body_json(response).await;
        assert_eq!(body["ttl_seconds"], 300);
        assert_eq!(
            body["iceServers"][0]["urls"][0],
            "turns:relay.example:443?transport=tcp"
        );
        assert!(!body.to_string().contains("fixture-secret"));
    }
    let response = send(&app, request(path, Some(ADMIN_TOKEN))).await;
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["cache-control"], "no-store");
    // Another source has a budget of its own. Two sources can share a cell of the
    // limiter, by design and once in 4096 runs (#1107); four others cannot all.
    let mut admitted = 0;
    for other in ["program", "inputs/a", "inputs/b", "inputs/c"] {
        let path = format!("/api/v1/preview/{other}/ice-config");
        let status = send(&app, request(&path, Some(ADMIN_TOKEN))).await.status();
        assert!(status == 200 || status == 429, "{other}: {status}");
        admitted += u32::from(status == 200);
    }
    assert!(admitted > 0, "one source used up the budget of all");
}

#[tokio::test]
async fn both_routes_protect_all_auth_failures_and_method_rejections() {
    for path in [
        "/api/v1/preview/program/ice-config",
        "/api/v1/preview/inputs/other/ice-config",
    ] {
        for disabled in [false, true] {
            let app = router_with_auth(None, None, disabled);
            for (token, status) in [
                (None, 401),
                (Some("invalid-token"), 401),
                (Some(VIEWER_TOKEN), if disabled { 401 } else { 403 }),
                (Some(SCOPED_TOKEN), if disabled { 401 } else { 403 }),
            ] {
                let response = send(&app, request(path, token)).await;
                assert_eq!(response.status().as_u16(), status);
                assert_eq!(response.headers()["cache-control"], "no-store");
            }
            let mut req = request(path, Some(ADMIN_TOKEN));
            *req.method_mut() = axum::http::Method::POST;
            let response = send(&app, req).await;
            assert_eq!(response.status(), 405);
            assert_eq!(response.headers()["cache-control"], "no-store");
        }
    }
}
