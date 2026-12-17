//! End-to-end tests for the layouts resource: CRUD, `ETag` round-trip, and
//! `If-Match` optimistic concurrency (`412`) — driven through the real router.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use axum::http::{header, StatusCode};
use serde_json::json;
use support::{
    body_json, get, harness, post_json, put_json, send, ADMIN_TOKEN, OPERATOR_TOKEN, SCOPED_TOKEN,
};

fn layout_body(name: &str) -> serde_json::Value {
    json!({ "name": name, "body": { "canvas": { "w": 1920, "h": 1080 }, "cells": [] } })
}

#[tokio::test]
async fn independent_bus_instances_require_complete_bindings_and_current_template() {
    let h = harness();
    let template = json!({"name":"Wall","body":{
        "canvas":{"width":320,"height":240,"fps":"25/1"},"layout":{"kind":"absolute"},
        "cells":[{"id":"hero","rect":{"x":0,"y":0,"w":1,"h":1},"source":{"input_id":"old"}}]
    }});
    let r = send(
        &h.router,
        post_json("/api/v1/layouts/wall", ADMIN_TOKEN, &template),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let make = |etag, bindings| {
        let mut request = post_json(
            "/api/v1/layouts/wall/instances/clean",
            ADMIN_TOKEN,
            &json!({"name":"Clean","bindings":bindings}),
        );
        request.headers_mut().insert(header::IF_MATCH, etag);
        request
    };
    let valid = r.headers()[header::ETAG].clone();
    assert_eq!(
        send(
            &h.router,
            make("W/\"9\"".parse().unwrap(), json!({"hero":null}))
        )
        .await
        .status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(
        send(&h.router, make(valid.clone(), json!({})))
            .await
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let created = send(&h.router, make(valid, json!({"hero":null}))).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(
        body_json(created).await["body"]["cells"][0]["source"],
        json!({})
    );
    let original = body_json(send(&h.router, get("/api/v1/layouts/wall", ADMIN_TOKEN)).await).await;
    assert_eq!(original["body"], template["body"]);
    let scoped = send(&h.router, get("/api/v1/buses", SCOPED_TOKEN)).await;
    assert_eq!(scoped.status(), StatusCode::OK);
    assert_eq!(body_json(scoped).await["buses"], json!([]));
}

#[tokio::test]
async fn binding_edit_is_sparse_atomic_scoped_and_revision_checked() {
    let h = harness();
    let template = json!({"name":"Wall","body":{
        "canvas":{"width":320,"height":240,"fps":"25/1"},"layout":{"kind":"absolute"},
        "audio":{"source":"old"},
        "cells":[{"id":"hero","rect":{"x":0,"y":0,"w":0.5,"h":1},"source":{"input_id":"old"}},
                 {"id":"other","rect":{"x":0.5,"y":0,"w":0.5,"h":1},"source":{"input_id":"aux"}}]
    }});
    let path = "/api/v1/layouts/scoped-layout";
    let created = send(&h.router, post_json(path, ADMIN_TOKEN, &template)).await;
    let revision = created.headers()[header::ETAG].clone();
    let edit = |token, bindings| {
        let mut req = support::patch_json(
            &format!("{path}/bindings"),
            token,
            &json!({"bindings":bindings}),
        );
        req.headers_mut().insert(header::IF_MATCH, revision.clone());
        req
    };
    let clear = json!({"hero":null});
    assert_eq!(
        send(&h.router, edit(SCOPED_TOKEN, clear.clone()))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    for invalid in [
        json!({}),
        json!({"hero":null,"missing":null}),
        json!({"hero":{"node":"local","plane":"video","producer":{"kind":"layout","id":"scoped-layout"}}}),
    ] {
        assert_eq!(
            send(&h.router, edit(ADMIN_TOKEN, invalid)).await.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    let applied = send(&h.router, edit(OPERATOR_TOKEN, clear.clone())).await;
    assert_eq!(applied.status(), StatusCode::OK);
    assert_ne!(applied.headers()[header::ETAG], revision);
    let layout = body_json(applied).await;
    let mut expected = template;
    expected["body"]["cells"][0]["source"] = json!({});
    expected["body"]["audio"] = json!("none");
    assert_eq!(layout["body"], expected["body"]);
    assert_eq!(layout["name"], "Wall");
    assert_eq!(
        send(&h.router, edit(OPERATOR_TOKEN, clear)).await.status(),
        StatusCode::PRECONDITION_FAILED
    );
}

/// BOLA ROW enumeration (OWASP API1, ADR-W005/ADR-W025): a layout is
/// object-scoped by its OWN id (`get_layout` 403s an out-of-scope id), so
/// `list_layouts` MUST filter ROWS to the principal's allowlist — by the same
/// parity as `list_devices`. `SCOPED_TOKEN` is scoped to `["scoped-layout"]`.
#[tokio::test]
async fn list_filters_layout_rows_to_the_scoped_allowlist() {
    let h = harness();
    for id in ["scoped-layout", "other-layout"] {
        let resp = send(
            &h.router,
            post_json(
                &format!("/api/v1/layouts/{id}"),
                ADMIN_TOKEN,
                &layout_body(id),
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    let resp = send(&h.router, get("/api/v1/layouts", SCOPED_TOKEN)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ids: Vec<String> = body_json(resp)
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        ids,
        vec!["scoped-layout".to_owned()],
        "a scoped principal must see ONLY its allowlisted layout rows (BOLA)"
    );

    let resp = send(&h.router, get("/api/v1/layouts", ADMIN_TOKEN)).await;
    assert_eq!(body_json(resp).await.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn create_then_get_round_trips_with_etag() {
    let h = harness();

    // Create.
    let resp = send(
        &h.router,
        post_json("/api/v1/layouts/main", OPERATOR_TOKEN, &layout_body("Main")),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let etag = resp
        .headers()
        .get(header::ETAG)
        .expect("create must return an ETag")
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(etag, "W/\"1\"", "a fresh resource is version 1");
    let created = body_json(resp).await;
    assert_eq!(created["id"], "main");
    assert_eq!(created["name"], "Main");

    // Get returns the same body and ETag.
    let resp = send(&h.router, get("/api/v1/layouts/main", OPERATOR_TOKEN)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::ETAG).unwrap().to_str().unwrap(),
        "W/\"1\""
    );
    let fetched = body_json(resp).await;
    assert_eq!(fetched["name"], "Main");
}

#[tokio::test]
async fn get_unknown_layout_is_404_problem_json() {
    let h = harness();
    let resp = send(&h.router, get("/api/v1/layouts/missing", OPERATOR_TOKEN)).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "application/problem+json"
    );
    let problem = body_json(resp).await;
    assert_eq!(problem["status"], 404);
    assert_eq!(problem["type"], "/problems/not-found");
}

#[tokio::test]
async fn update_with_matching_if_match_succeeds_and_bumps_version() {
    let h = harness();
    send(
        &h.router,
        post_json("/api/v1/layouts/main", OPERATOR_TOKEN, &layout_body("Main")),
    )
    .await;

    // Update with the correct If-Match (version 1).
    let resp = send(
        &h.router,
        put_json(
            "/api/v1/layouts/main",
            OPERATOR_TOKEN,
            Some("W/\"1\""),
            &layout_body("Renamed"),
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::ETAG).unwrap().to_str().unwrap(),
        "W/\"2\"",
        "a successful update bumps the version"
    );
    let updated = body_json(resp).await;
    assert_eq!(updated["name"], "Renamed");
}

#[tokio::test]
async fn update_with_stale_if_match_is_412() {
    let h = harness();
    send(
        &h.router,
        post_json("/api/v1/layouts/main", OPERATOR_TOKEN, &layout_body("Main")),
    )
    .await;
    // First update -> now version 2.
    send(
        &h.router,
        put_json(
            "/api/v1/layouts/main",
            OPERATOR_TOKEN,
            Some("W/\"1\""),
            &layout_body("V2"),
        ),
    )
    .await;

    // A second operator still holding version 1 must be rejected.
    let resp = send(
        &h.router,
        put_json(
            "/api/v1/layouts/main",
            OPERATOR_TOKEN,
            Some("W/\"1\""),
            &layout_body("Clobber"),
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    let problem = body_json(resp).await;
    assert_eq!(problem["status"], 412);
    assert_eq!(problem["type"], "/problems/version-conflict");

    // The stale write did NOT take effect.
    let resp = send(&h.router, get("/api/v1/layouts/main", OPERATOR_TOKEN)).await;
    let current = body_json(resp).await;
    assert_eq!(current["name"], "V2", "the clobbering write was rejected");
}

#[tokio::test]
async fn update_without_if_match_is_precondition_required() {
    let h = harness();
    send(
        &h.router,
        post_json("/api/v1/layouts/main", OPERATOR_TOKEN, &layout_body("Main")),
    )
    .await;
    let resp = send(
        &h.router,
        put_json(
            "/api/v1/layouts/main",
            OPERATOR_TOKEN,
            None,
            &layout_body("X"),
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::PRECONDITION_REQUIRED);
    let problem = body_json(resp).await;
    assert_eq!(problem["type"], "/problems/precondition-required");
}

#[tokio::test]
async fn list_returns_created_layouts_sorted() {
    let h = harness();
    send(
        &h.router,
        post_json("/api/v1/layouts/bbb", OPERATOR_TOKEN, &layout_body("B")),
    )
    .await;
    send(
        &h.router,
        post_json("/api/v1/layouts/aaa", OPERATOR_TOKEN, &layout_body("A")),
    )
    .await;
    let resp = send(&h.router, get("/api/v1/layouts", OPERATOR_TOKEN)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let list = body_json(resp).await;
    let arr = list.as_array().expect("list is an array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], "aaa", "id-sorted order");
    assert_eq!(arr[1]["id"], "bbb");
}

#[tokio::test]
async fn delete_requires_admin_role() {
    let h = harness();
    send(
        &h.router,
        post_json("/api/v1/layouts/main", ADMIN_TOKEN, &layout_body("Main")),
    )
    .await;
    // Operator may not delete (Administer action).
    let req = axum::http::Request::builder()
        .method("DELETE")
        .uri("/api/v1/layouts/main")
        .header(header::AUTHORIZATION, format!("Bearer {OPERATOR_TOKEN}"))
        .header(header::IF_MATCH, "W/\"1\"")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Admin may delete.
    let req = axum::http::Request::builder()
        .method("DELETE")
        .uri("/api/v1/layouts/main")
        .header(header::AUTHORIZATION, format!("Bearer {ADMIN_TOKEN}"))
        .header(header::IF_MATCH, "W/\"1\"")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // It is gone.
    let resp = send(&h.router, get("/api/v1/layouts/main", ADMIN_TOKEN)).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
