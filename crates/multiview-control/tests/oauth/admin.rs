//! `/api/v1/connected-apps`.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use multiview_control::{router, router_with, Surface};
use serde_json::json;

use super::fixture::*;
use super::support::{
    delete_if_match, get as get_as, ADMIN_TOKEN, OPERATOR_TOKEN, TALLY_SCOPED_ADMIN_TOKEN,
    VIEWER_TOKEN,
};

const APPS: &str = "/api/v1/connected-apps";

fn disconnect(id: &str, token: &str) -> Request<Body> {
    delete_if_match(&format!("{APPS}/{id}"), token, None)
}

#[tokio::test]
async fn an_admin_lists_and_disconnects_apps_on_either_listener() {
    let f = fixture();
    let admin = router(f.state.clone());
    let tokens = f.sign_in(OPERATOR_TOKEN, "operate").await;
    f.clock.advance(5);
    let other = f.sign_in(VIEWER_TOKEN, "view").await;
    f.clock.advance(5);
    let ping = |token: &str| {
        Request::post("/mcp")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header("mcp-protocol-version", "2025-11-25")
            .body(Body::from(
                json!({"jsonrpc":"2.0","id":1,"method":"ping"}).to_string(),
            ))
            .unwrap()
    };
    assert_eq!(f.send(ping(&tokens.access)).await.status, StatusCode::OK);
    for app in [&admin, &f.front] {
        let listed = answer(app, get_as(APPS, ADMIN_TOKEN)).await;
        let apps = listed.json();
        let id = apps[0]["id"].as_str().unwrap();
        assert_eq!(
            apps[0],
            json!({"id":id,"client_id":CLIENT,"client_host":"app.example",
                "claimed_name":"Test <b>App</b>","access":"operate",
                "parent_key_id":"operator-key","connected_at":1_800_000_000_u64,
                "last_used_at":1_800_000_010_u64,
                "expires_at":1_800_000_000_u64 + 90 * 24 * 60 * 60})
        );
        assert_eq!(apps[1]["access"], "view");
        assert!(apps[1].get("last_used_at").is_none());
        for secret in [&tokens.access, &tokens.refresh, &other.access] {
            assert!(!listed.text.contains(secret.as_str()));
        }
    }
    let id = f.oauth.grants()[0].id.to_string();
    let done = answer(&admin, disconnect(&id, ADMIN_TOKEN)).await;
    assert_eq!(done.status, StatusCode::NO_CONTENT);
    let refused = f.send(ping(&tokens.access)).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    let refused = f.refresh(&tokens.refresh, &[]).await;
    assert_eq!(refused.json()["error"], "invalid_grant");
    assert_eq!(f.send(ping(&other.access)).await.status, StatusCode::OK);
    // Already gone is not the same as failed.
    for id in [id.as_str(), "nonsense"] {
        let gone = answer(&admin, disconnect(id, ADMIN_TOKEN)).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND);
        assert_eq!(gone.json()["type"], "/problems/not-found");
    }
    let entries = f.state.audit.list(Some(&format!("oauth:{id}"))).unwrap();
    assert_eq!(entries[0].actor, "admin-key");
    assert_eq!(entries[0].parent_key_id.as_deref(), Some("operator-key"));
}

#[tokio::test]
async fn only_an_unscoped_admin_may_see_or_disconnect_apps() {
    let f = fixture();
    let app = f.sign_in(ADMIN_TOKEN, "operate").await.access;
    let id = f.oauth.grants()[0].id.to_string();
    for (token, status) in [
        (OPERATOR_TOKEN, StatusCode::FORBIDDEN),
        (VIEWER_TOKEN, StatusCode::FORBIDDEN),
        (TALLY_SCOPED_ADMIN_TOKEN, StatusCode::FORBIDDEN),
        (app.as_str(), StatusCode::UNAUTHORIZED),
        ("junk", StatusCode::UNAUTHORIZED),
    ] {
        assert_eq!(f.send(get_as(APPS, token)).await.status, status);
        assert_eq!(f.send(disconnect(&id, token)).await.status, status);
    }
    assert_eq!(f.oauth.grants().len(), 1);
}

#[tokio::test]
async fn a_failed_save_is_a_503_and_can_be_repeated() {
    let f = fixture();
    f.sign_in(OPERATOR_TOKEN, "view").await;
    let id = f.oauth.grants()[0].id.to_string();
    let away = f.dir.with_extension("away");
    std::fs::rename(&f.dir, &away).unwrap();
    std::fs::write(&f.dir, "").unwrap();
    let failed = f.send(disconnect(&id, ADMIN_TOKEN)).await;
    assert_eq!(failed.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(failed.json()["type"], "/problems/connected-app-storage");
    assert_eq!(failed.header("retry-after"), "5");
    let detail = failed.json()["detail"].as_str().unwrap().to_owned();
    assert!(detail.contains("able to connect again after a restart"));
    assert!(detail.contains("Try again"));
    std::fs::remove_file(&f.dir).unwrap();
    std::fs::rename(&away, &f.dir).unwrap();
    let again = f.send(disconnect(&id, ADMIN_TOKEN)).await;
    assert_eq!(again.status, StatusCode::NOT_FOUND);
    let stored = std::fs::read_to_string(f.dir.join("grants.json")).unwrap();
    assert!(!stored.contains(&id), "the repeat made it durable");
}

#[tokio::test]
async fn with_sign_in_off_the_list_is_empty() {
    let mut state = fixture().state;
    state.oauth = None;
    let app = router_with(state, Surface::FrontDoor);
    let listed = answer(&app, get_as(APPS, ADMIN_TOKEN)).await;
    assert_eq!(
        (listed.status, listed.text.as_str()),
        (StatusCode::OK, "[]")
    );
    let gone = answer(&app, disconnect("x", ADMIN_TOKEN)).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

/// `204` means saved. Until then the app is already refused.
#[tokio::test]
async fn a_disconnect_is_answered_only_after_it_is_saved() {
    use std::sync::{Arc, Condvar, Mutex};
    let f = fixture();
    let app = f.sign_in(OPERATOR_TOKEN, "view").await;
    let id = f.oauth.grants()[0].id.to_string();
    let ping = || {
        Request::post("/mcp")
            .header(header::AUTHORIZATION, format!("Bearer {}", app.access))
            .header(header::CONTENT_TYPE, "application/json")
            .header("mcp-protocol-version", "2025-11-25")
            .body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#))
            .unwrap()
    };
    assert_eq!(f.send(ping()).await.status, StatusCode::OK);

    let gate = Arc::new((Mutex::new(true), Condvar::new()));
    let hook = Arc::clone(&gate);
    f.oauth.set_save_hook(Arc::new(move || {
        let mut held = hook.0.lock().unwrap();
        while *held {
            held = hook.1.wait(held).unwrap();
        }
    }));
    let (admin, request) = (router(f.state.clone()), disconnect(&id, ADMIN_TOKEN));
    let removal = tokio::spawn(async move { answer(&admin, request).await });
    for _ in 0..1000 {
        if f.oauth.queued() == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!removal.is_finished(), "answered before the save");
    assert_eq!(f.send(ping()).await.status, StatusCode::UNAUTHORIZED);
    let stored = || std::fs::read_to_string(f.dir.join("grants.json")).unwrap();
    assert!(stored().contains(&id), "not saved yet");

    *gate.0.lock().unwrap() = false;
    gate.1.notify_all();
    assert_eq!(removal.await.unwrap().status, StatusCode::NO_CONTENT);
    assert!(!stored().contains(&id));
}
