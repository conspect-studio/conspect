//! Browser sign-in for MCP clients (#1072) through the real wiring, in the
//! layout production uses: `[network] mode = "direct"` with a static
//! `cert_file` / `key_file` and no `[network.tls]`.
//!
//! * the TCP door and the HTTP/3 door serve the front-door router: OAuth and
//!   the 401 challenge are there;
//! * the `[control]` listener, plain or with `[control.tls]`, serves the admin
//!   router: every OAuth path is 404 and the challenge is plain `Bearer`;
//! * every other route answers the same on both;
//! * connected apps are stored beside the configuration, and an unusable
//!   store turns off sign-in only.
#![cfg(all(feature = "tls", feature = "catalogue", unix))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

#[allow(dead_code)] // reason: shared with `oauth_isolation`, which uses all of it.
#[path = "support/oauth_run.rs"]
mod oauth_run;

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use oauth_run::{client_from, status, Run};

/// The 401 challenge of an anonymous MCP call.
async fn challenge(base: &str) -> String {
    let response = client_from(None)
        .post(format!("{base}/mcp"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let header = response.headers().get("www-authenticate").unwrap();
    header.to_str().unwrap().to_owned()
}

/// `sign_in_url` as an administrator reads it.
async fn sign_in_url(base: &str) -> serde_json::Value {
    let request = client_from(None)
        .get(format!("{base}/api/v1/connected-apps"))
        .bearer_auth(format!("admin.{SECRET}"));
    let text = request.send().await.unwrap().text().await.unwrap();
    let list: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(list["apps"].is_array(), "{text}");
    list["sign_in_url"].clone()
}

const SECRET: &str = "door-test-secret";

/// Paths of browser sign-in, with the front door's answer to a bare GET.
const SIGN_IN: [(&str, u16); 6] = [
    ("/.well-known/oauth-protected-resource", 200),
    ("/.well-known/oauth-protected-resource/mcp", 200),
    ("/.well-known/oauth-authorization-server", 200),
    ("/oauth/authorize", 400),
    ("/oauth/token", 405),
    ("/oauth/revoke", 405),
];

const SHARED: [&str; 14] = [
    "/",
    "/docs",
    "/asyncapi.json",
    "/api/v1/openapi.json",
    "/api/v1/auth/status",
    "/api/v1/health",
    "/api/v1/sources",
    "/api/v1/connected-apps",
    "/api/v1/tls/status",
    "/tls-setup",
    "/mcp/server-card",
    "/.well-known/api-catalog",
    "/x-nmos/node/v1.3/self",
    "/hls/none/index.m3u8",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_front_door_serves_sign_in() {
    std::env::set_var("MULTIVIEW_CONTROL_TOKEN", SECRET);
    for control_tls in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(temp.path()).unwrap();
        let run = Run::start(&dir, control_tls).await;
        let (door, admin) = (run.door_url(), run.admin_url(control_tls));
        for (path, expected) in SIGN_IN {
            assert_eq!(status(&door, path).await, expected, "door {path}");
            assert_eq!(run.h3_status(path).await, expected, "h3 {path}");
            assert_eq!(status(&admin, path).await, 404, "admin {path}");
        }
        for path in SHARED {
            let expected = status(&admin, path).await;
            assert_eq!(status(&door, path).await, expected, "door {path}");
            assert_eq!(run.h3_status(path).await, expected, "h3 {path}");
        }
        // Both listeners name the same address: the door's configured one.
        let expected = format!("https://door.example.org:{}/mcp", run.door.port());
        for base in [&door, &admin] {
            assert_eq!(sign_in_url(base).await, serde_json::json!(expected));
        }
        assert!(challenge(&door).await.contains("resource_metadata="));
        assert_eq!(challenge(&admin).await, "Bearer");
        run.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_store_sits_beside_the_configuration_and_fails_closed_alone() {
    std::env::set_var("MULTIVIEW_CONTROL_TOKEN", SECRET);
    let temp = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(temp.path()).unwrap();
    let run = Run::start(&dir, false).await;
    let store = dir.join(".multiview/oauth");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&store), 0o700);
    assert_eq!(mode(&store.join("grants.json")), 0o600);
    run.stop().await;

    std::fs::write(store.join("grants.json"), "corrupt").unwrap();
    let run = Run::start(&dir, false).await;
    let door = run.door_url();
    for (path, _) in SIGN_IN {
        assert_eq!(status(&door, path).await, 404, "{path}");
    }
    assert!(sign_in_url(&door).await.is_null());
    assert_eq!(challenge(&door).await, "Bearer");
    assert_eq!(status(&door, "/api/v1/auth/status").await, 200);
    run.stop().await;
    let kept = std::fs::read_to_string(store.join("grants.json")).unwrap();
    assert_eq!(kept, "corrupt", "the file is left for the operator");
}
