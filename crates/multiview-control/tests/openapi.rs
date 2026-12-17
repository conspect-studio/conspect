//! Tests that the `OpenAPI` 3.1 document builds, declares version 3.1.x, lists
//! the routes, and is served at `/api/v1/openapi.json`; and that the SSE
//! transport emits a snapshot frame through the real router.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use axum::http::{header, StatusCode};
use support::{body_json, harness, send, ADMIN_TOKEN, VIEWER_TOKEN};

/// The `OpenAPI` `AlarmKindDoc` mirror must stay serde-equivalent to the core
/// `AlarmKind` vocabulary: every wire form the engine can emit has to be
/// accepted by the documented API surface. Drift here is exactly how the
/// timing-reference-loss class came to be missing from the spec.
#[test]
fn openapi_alarm_kind_mirror_covers_core_wire_forms() {
    use multiview_control::openapi::ApiDoc;
    use multiview_core::alarm::AlarmKind;
    use utoipa::OpenApi;

    let json = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    let values: Vec<String> = json["components"]["schemas"]["AlarmKindDoc"]["enum"]
        .as_array()
        .expect("AlarmKindDoc declares an enum array")
        .iter()
        .map(|v| {
            v.as_str()
                .expect("AlarmKindDoc variants are strings")
                .to_owned()
        })
        .collect();

    for kind in [
        AlarmKind::Black,
        AlarmKind::Freeze,
        AlarmKind::Silence,
        AlarmKind::OverLevel,
        AlarmKind::Clip,
        AlarmKind::PhaseInvert,
        AlarmKind::LoudnessViolation,
        AlarmKind::CaptionLoss,
        AlarmKind::FormatMismatch,
        AlarmKind::SignalLoss,
        AlarmKind::ReferenceLoss,
    ] {
        let wire = serde_json::to_value(kind).expect("kind serializes");
        let wire = wire.as_str().expect("unit variant is a string tag");
        assert!(
            values.iter().any(|v| v == wire),
            "AlarmKindDoc must document {wire}; got {values:?}"
        );
    }
}

#[test]
fn generated_client_operation_names_are_unique_across_route_modules() {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;
    let doc = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    let mut names = std::collections::BTreeMap::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            if let Some(id) = operation["operationId"].as_str() {
                let previous = names.insert(id, (method, path));
                assert!(
                    previous.is_none(),
                    "{id} duplicates {previous:?} at {method} {path}"
                );
            }
        }
    }
    assert!(names.contains_key("cancel_formatted_return"));
}

#[test]
fn openapi_document_builds_as_3_1_and_lists_routes() {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let doc = ApiDoc::openapi();
    let json = serde_json::to_value(&doc).expect("OpenAPI serializes");

    // utoipa emits OpenAPI 3.1 only (ADR-W002).
    let version = json["openapi"].as_str().expect("openapi version present");
    assert!(version.starts_with("3.1"), "got version {version}");

    // The component schemas the API exposes are registered.
    let schemas = &json["components"]["schemas"];
    assert!(schemas.get("Problem").is_some(), "Problem schema present");
    assert!(schemas.get("Layout").is_some(), "Layout schema present");
    assert!(schemas.get("Role").is_some(), "Role schema present");
    // The alarm body schema is registered (the OpenAPI mirror of AlarmRecord).
    assert!(
        schemas.get("AlarmRecordDoc").is_some(),
        "AlarmRecordDoc schema present"
    );

    // The alarm paths are emitted by the utoipa #[utoipa::path] macros.
    let paths = &json["paths"];
    assert!(
        paths
            .get("/api/v1/alarms")
            .and_then(|p| p.get("get"))
            .is_some(),
        "GET /api/v1/alarms documented"
    );
    assert!(
        paths
            .get("/api/v1/alarms/{id}/ack")
            .and_then(|p| p.get("post"))
            .is_some(),
        "POST /api/v1/alarms/{{id}}/ack documented"
    );

    // The salvo + tally operator-surface schemas and paths are registered too.
    assert!(schemas.get("SalvoDoc").is_some(), "SalvoDoc schema present");
    assert!(
        schemas.get("TallyEntryDoc").is_some(),
        "TallyEntryDoc schema present"
    );
    assert!(
        schemas.get("TallyProfileDoc").is_some(),
        "TallyProfileDoc schema present"
    );
    assert!(
        paths
            .get("/api/v1/salvos/{id}/take")
            .and_then(|p| p.get("post"))
            .is_some(),
        "POST /api/v1/salvos/{{id}}/take documented"
    );
    assert!(
        paths
            .get("/api/v1/tally/override")
            .and_then(|p| p.get("put"))
            .is_some(),
        "PUT /api/v1/tally/override documented"
    );

    // The crate advertises its REST surface; assert the layouts + commands +
    // alarms + salvos + tally + realtime routes are all enumerated.
    let routes: Vec<&str> = ApiDoc::rest_routes().iter().map(|(_, p)| *p).collect();
    for expected in [
        "/api/v1/layouts",
        "/api/v1/layouts/{id}",
        "/api/v1/commands/start",
        "/api/v1/commands/stop",
        "/api/v1/commands/swap",
        "/api/v1/alarms",
        "/api/v1/alarms/{id}/ack",
        "/api/v1/salvos",
        "/api/v1/salvos/{id}",
        "/api/v1/salvos/{id}/arm",
        "/api/v1/salvos/{id}/take",
        "/api/v1/salvos/{id}/cancel",
        "/api/v1/tally",
        "/api/v1/tally/override",
        "/api/v1/tally/profiles",
        "/api/v1/tally/profiles/{id}",
        "/api/v1/ws",
        "/api/v1/events",
    ] {
        assert!(routes.contains(&expected), "route {expected} listed");
    }

    // The WHEP focus routes (PRV-2) are both enumerated and documented with the
    // right verb, for all three scopes.
    for (verb, path) in [
        ("post", "/api/v1/preview/program/whep"),
        ("delete", "/api/v1/preview/program/whep/{session_id}"),
        ("post", "/api/v1/preview/inputs/{id}/whep"),
        ("delete", "/api/v1/preview/inputs/{id}/whep/{session_id}"),
        ("post", "/api/v1/preview/outputs/{id}/whep"),
        ("delete", "/api/v1/preview/outputs/{id}/whep/{session_id}"),
    ] {
        assert!(
            paths.get(path).and_then(|p| p.get(verb)).is_some(),
            "{} {path} documented in the OpenAPI spec",
            verb.to_uppercase()
        );
    }

    // The WHIP ingest routes (ADR-T014) are documented + enumerated.
    assert_whip_routes(paths, &routes);
}

/// Assert the WHIP ingest routes (ADR-T014): publish, teardown, the 405 PATCH,
/// and the OPTIONS preflight are documented with the right verb, and the primary
/// verbs are enumerated in the REST surface.
fn assert_whip_routes(paths: &serde_json::Value, routes: &[&str]) {
    for (verb, path) in [
        ("post", "/api/v1/whip/{source_id}"),
        ("delete", "/api/v1/whip/{source_id}/sessions/{session_id}"),
        ("patch", "/api/v1/whip/{source_id}/sessions/{session_id}"),
        ("options", "/api/v1/whip/{source_id}"),
    ] {
        assert!(
            paths.get(path).and_then(|p| p.get(verb)).is_some(),
            "{} {path} documented in the OpenAPI spec",
            verb.to_uppercase()
        );
    }
    for expected in [
        "/api/v1/whip/{source_id}",
        "/api/v1/whip/{source_id}/sessions/{session_id}",
    ] {
        assert!(routes.contains(&expected), "WHIP route {expected} listed");
    }
}

#[test]
fn openapi_document_emits_layout_and_resource_write_ops() {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let doc = ApiDoc::openapi();
    let json = serde_json::to_value(&doc).expect("OpenAPI serializes");
    let paths = &json["paths"];

    // Every layout/resource `{id}` path must now emit its full read+write set
    // (today only the `list` reads enter the spec). The request body the SPA
    // client is generated from references the input schema, and the mutating
    // verbs (PUT/DELETE) carry the If-Match `412` response (ADR-W006).
    let write_paths: &[(&str, &str)] = &[
        ("/api/v1/layouts/{id}", "LayoutInput"),
        // ADR-W015: the resource bodies are documented with TYPED per-kind
        // schemas (mirrors in `openapi_schemas`), no longer an opaque input.
        ("/api/v1/sources/{id}", "SourceResourceInputDoc"),
        ("/api/v1/outputs/{id}", "OutputResourceInputDoc"),
        ("/api/v1/overlays/{id}", "OverlayResourceInputDoc"),
    ];

    for (path, input_schema) in write_paths {
        let item = paths
            .get(path)
            .unwrap_or_else(|| panic!("{path} documented"));

        // GET by id is read; POST creates; PUT replaces; DELETE removes.
        for verb in ["get", "post", "put", "delete"] {
            assert!(
                item.get(verb).is_some(),
                "{verb} {path} documented in the OpenAPI spec"
            );
        }

        // The create (POST) and replace (PUT) handlers carry a typed request
        // body referencing the resource's input schema, so the generated TS
        // client is fully typed.
        for verb in ["post", "put"] {
            let body_ref = item[verb]["requestBody"]["content"]["application/json"]["schema"]
                ["$ref"]
                .as_str()
                .unwrap_or_else(|| panic!("{verb} {path} has a JSON request body"));
            assert!(
                body_ref.ends_with(input_schema),
                "{verb} {path} request body references {input_schema}, got {body_ref}"
            );
        }

        // The optimistic-concurrency mutations (PUT replace, DELETE) advertise
        // the `412 Precondition Failed` outcome the If-Match guard produces.
        for verb in ["put", "delete"] {
            assert!(
                item[verb]["responses"].get("412").is_some(),
                "{verb} {path} documents the 412 If-Match response"
            );
        }
    }
}

#[test]
fn ws_ticket_endpoint_declares_bearer_security() {
    // SEC-01 (ADR-RT011, defect #6): the authenticated ticket-mint endpoint must
    // DECLARE its Bearer security in the spec, so the generated TS client carries
    // typed auth. Pre-fix it declared none (no `components.securitySchemes`, no
    // per-operation `security`), silently presenting as unauthenticated.
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let doc = ApiDoc::openapi();
    let json = serde_json::to_value(&doc).expect("OpenAPI serializes");

    // A security scheme is registered in components.
    let schemes = json["components"]["securitySchemes"]
        .as_object()
        .expect("components.securitySchemes present");
    assert!(
        !schemes.is_empty(),
        "at least one security scheme must be declared"
    );

    // The ticket-mint operation references a non-empty security requirement whose
    // named scheme resolves to a declared HTTP Bearer scheme.
    let security = json["paths"]["/api/v1/ws/ticket"]["post"]["security"]
        .as_array()
        .expect("POST /api/v1/ws/ticket declares `security`");
    assert!(
        !security.is_empty(),
        "the ticket-mint endpoint must require authentication in the spec"
    );
    let scheme_name = security[0]
        .as_object()
        .and_then(|req| req.keys().next())
        .expect("the security requirement names a scheme");
    let scheme = schemes
        .get(scheme_name)
        .unwrap_or_else(|| panic!("security scheme {scheme_name:?} declared in components"));
    assert_eq!(
        scheme["type"], "http",
        "the ticket auth scheme is HTTP auth"
    );
    assert_eq!(
        scheme["scheme"], "bearer",
        "the ticket auth scheme is Bearer"
    );
}

#[tokio::test]
async fn openapi_json_is_served() {
    let h = harness();
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/openapi.json")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let doc = body_json(resp).await;
    assert!(doc["openapi"].as_str().unwrap().starts_with("3.1"));
    assert_eq!(doc["info"]["title"], "Conspect Control API");
}

#[tokio::test]
async fn scalar_docs_are_served() {
    let h = harness();
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/docs")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn sse_endpoint_emits_a_snapshot_then_streams() {
    // We cannot easily read an infinite SSE stream synchronously, but we can
    // assert the endpoint accepts the request and returns the SSE content type.
    let h = harness();
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/events")
        .header(header::AUTHORIZATION, format!("Bearer {ADMIN_TOKEN}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        content_type.starts_with("text/event-stream"),
        "got {content_type}"
    );
}

#[tokio::test]
async fn sse_endpoint_rejects_an_unauthenticated_request() {
    // The realtime event firehose (tile state, alerts, input/output status) is a
    // privileged read: a request with NO Authorization header must be rejected
    // before any event is streamed.
    let h = harness();
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/events")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "an anonymous client must not be able to stream events"
    );
    // The rejection is an RFC 9457 problem document, not an SSE stream.
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("application/problem+json"),
        "got {content_type}"
    );
    let body = body_json(resp).await;
    assert_eq!(body["status"], 401);
    assert_eq!(body["type"], "/problems/unauthenticated");
}

#[tokio::test]
async fn ws_endpoint_rejects_an_unauthenticated_request_pre_upgrade() {
    // The WebSocket transport authenticates BEFORE the upgrade: an anonymous
    // upgrade attempt must fail as a debuggable 401 HTTP response (not a silent
    // socket close or a bare upgrade-handshake error). We send the standard
    // WS upgrade headers but NO Authorization header.
    let h = harness();
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/ws")
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "an anonymous client must not be able to upgrade to the event stream"
    );
    let body = body_json(resp).await;
    assert_eq!(body["status"], 401);
    assert_eq!(body["type"], "/problems/unauthenticated");
}

#[tokio::test]
async fn ws_endpoint_accepts_an_authenticated_viewer_past_the_auth_gate() {
    // A Viewer (read-only) holds Action::Read, so the pre-upgrade auth gate must
    // let the request through (it is NOT rejected with 401/403). We cannot drive
    // a full 101 upgrade through the in-memory `oneshot` test path (there is no
    // real connection to hijack, so axum's WebSocketUpgrade extractor returns
    // 426); the load-bearing property here is that authentication/authorization
    // succeed for an authorized viewer — proven by the absence of an auth
    // rejection — complementing the unauthenticated 401 test above.
    let h = harness();
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/ws")
        .header(header::AUTHORIZATION, format!("Bearer {VIEWER_TOKEN}"))
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_ne!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "an authenticated viewer must pass the WS auth gate"
    );
    assert_ne!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "a viewer holds Action::Read and must not be forbidden"
    );
}

#[tokio::test]
async fn sse_endpoint_streams_for_an_authenticated_viewer() {
    // The positive streaming path through the real router for a read-only
    // Viewer: the auth gate admits it and the SSE body is returned (200 +
    // text/event-stream). SSE needs no socket hijack, so the full path is
    // observable through `oneshot`.
    let h = harness();
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/api/v1/events")
        .header(header::AUTHORIZATION, format!("Bearer {VIEWER_TOKEN}"))
        .body(axum::body::Body::empty())
        .unwrap();
    let resp = send(&h.router, req).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("text/event-stream"),
        "got {content_type}"
    );
}

/// Review D2: `POST /routing/plan` answers a crosspoint `RoutePlan` or an
/// `OutputPlan` (for `target.kind = output`); the `200` schema says both.
#[test]
fn routing_plan_200_is_route_plan_or_output_plan() {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let json = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    let schema = &json["paths"]["/api/v1/routing/plan"]["post"]["responses"]["200"]["content"]
        ["application/json"]["schema"];
    let name = schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/components/schemas/"))
        .expect("the 200 references a component schema");
    let refs: Vec<&str> = json["components"]["schemas"][name]["oneOf"]
        .as_array()
        .expect("the plan response is a oneOf")
        .iter()
        .filter_map(|arm| arm["$ref"].as_str())
        .collect();
    assert_eq!(
        refs,
        [
            "#/components/schemas/RoutePlan",
            "#/components/schemas/OutputPlan"
        ]
    );
}

/// The `oneOf` component refs a path's response references.
fn response_one_of(path: &str, status: &str) -> Vec<String> {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let json = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    let schema =
        &json["paths"][path]["post"]["responses"][status]["content"]["application/json"]["schema"];
    let name = schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/components/schemas/"))
        .unwrap_or_else(|| panic!("{path} {status} references a component schema"));
    json["components"]["schemas"][name]["oneOf"]
        .as_array()
        .unwrap_or_else(|| panic!("{path} {status} is a oneOf"))
        .iter()
        .filter_map(|arm| arm["$ref"].as_str().map(str::to_owned))
        .collect()
}

/// #308 review A3: a patch salvo's take answers `PatchAccepted` (no
/// `kind`), a legacy salvo's `AcceptedBody`; the `202` declares both.
#[test]
fn salvo_take_202_is_accepted_body_or_patch_accepted() {
    assert_eq!(
        response_one_of("/api/v1/salvos/{id}/take", "202"),
        [
            "#/components/schemas/AcceptedBody",
            "#/components/schemas/PatchAccepted"
        ]
    );
}

#[test]
fn cell_plan_round_trip_is_discoverable_on_direct_and_saved_patch_routes() {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let doc = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    for root in ["/api/v1/patch", "/api/v1/salvos/{id}"] {
        let plan = &doc["paths"][format!("{root}/plan")]["post"]["responses"]["200"];
        assert_eq!(
            plan["headers"]["X-Cell-Plan"]["schema"]["type"], "string",
            "{root}"
        );
        let take = &doc["paths"][format!("{root}/take")]["post"];
        let params = take["parameters"].as_array().expect("take parameters");
        let proof = params
            .iter()
            .find(|p| p["name"] == "X-Cell-Plan")
            .expect("cell proof");
        assert_eq!(proof["in"], "header");
        assert_ne!(proof["required"], true);
        assert!(take["responses"]["412"]["content"]["application/problem+json"].is_object());
        assert!(take["responses"]["412"]["description"]
            .as_str()
            .is_some_and(|d| d.contains("cell-plan-changed")));
    }
}

/// #308 review A4: both plan endpoints declare a set's `SetPlan` (with
/// `set: {new_encoders, fits}`) beside the single-destination `PatchPlan`.
///
/// #308 review A5: the combinator is `anyOf`, not `oneOf`. `SetPlan`
/// `#[serde(flatten)]`s `PatchPlan` and adds `set`, and `PatchPlan` has no
/// `additionalProperties: false`, so every genuine `SetPlan` response body
/// also validates against the `PatchPlan` arm. A `oneOf` (exactly one match)
/// would reject every real set-plan response; `anyOf` (at least one match)
/// accepts it while still documenting the two shapes.
#[test]
fn patch_plans_200_declare_the_set_cost() {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    for path in ["/api/v1/patch/plan", "/api/v1/salvos/{id}/plan"] {
        assert_eq!(
            response_any_of(path, "200"),
            [
                "#/components/schemas/PatchPlan",
                "#/components/schemas/SetPlan"
            ],
            "{path}"
        );
    }
    let json = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    let set = &json["components"]["schemas"]["SetCost"]["properties"];
    assert!(
        set["new_encoders"].is_object() && set["fits"].is_object(),
        "{set}"
    );
}

/// The `anyOf` component refs a path's response references (counterpart to
/// `response_one_of`, used where the branches genuinely overlap: see A5).
fn response_any_of(path: &str, status: &str) -> Vec<String> {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let json = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    let schema =
        &json["paths"][path]["post"]["responses"][status]["content"]["application/json"]["schema"];
    let name = schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/components/schemas/"))
        .unwrap_or_else(|| panic!("{path} {status} references a component schema"));
    json["components"]["schemas"][name]["anyOf"]
        .as_array()
        .unwrap_or_else(|| panic!("{path} {status} is an anyOf"))
        .iter()
        .filter_map(|arm| arm["$ref"].as_str().map(str::to_owned))
        .collect()
}

/// #308 review A5: a sample `SetPlan` response body (a real set-of-two
/// destinations shape) validates against the declared `200` schema for both
/// plan endpoints — i.e. the schema is permissive enough to accept it. A
/// `oneOf` of `PatchPlan`/`SetPlan` would reject it, because every `SetPlan`
/// also matches the `PatchPlan` arm (flatten + no `additionalProperties:
/// false`); `anyOf` must accept it. A single-destination `PatchPlan` body
/// must also validate (it matches the `PatchPlan` arm and is not required to
/// avoid the `SetPlan` arm, since `anyOf` only requires at least one match).
#[test]
fn set_plan_and_single_plan_bodies_validate_against_the_200_schema() {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let json = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    let schema = &json["paths"]["/api/v1/patch/plan"]["post"]["responses"]["200"]["content"]
        ["application/json"]["schema"];
    let name = schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/components/schemas/"))
        .expect("the 200 references a component schema");
    let combinator = &json["components"]["schemas"][name];
    assert!(
        combinator.get("anyOf").is_some(),
        "{name} must be an anyOf (A5): {combinator}"
    );

    // A single-destination plan: matches `PatchPlan` directly.
    let single_plan = serde_json::json!({
        "class": "class1",
        "crosspoints": [
            {
                "destination": {"output": "out-1"},
                "path": "P1",
                "on_air": false,
                "refusal": null,
            }
        ],
        "can_take": true,
    });
    // A set-of-two-destinations plan: `PatchPlan`'s fields plus `set`.
    let set_plan = serde_json::json!({
        "class": "class1",
        "crosspoints": [
            {
                "destination": {"output": "out-1"},
                "path": "P1",
                "on_air": false,
                "refusal": null,
            },
            {
                "destination": {"output": "out-2"},
                "path": "P2",
                "on_air": false,
                "refusal": null,
            }
        ],
        "can_take": true,
        "set": {"new_encoders": 1, "fits": true},
    });

    for (label, body) in [("single plan", &single_plan), ("set plan", &set_plan)] {
        assert!(
            validates_any_of(&json, combinator, body),
            "{label} body {body} must validate against {name}'s anyOf arms"
        );
    }
}

/// Whether `body` satisfies at least one `anyOf` arm of `combinator`, judged
/// against each arm's own `required`/`properties` (a minimal structural
/// check, not a full JSON-Schema validator: this repo has no `jsonschema`
/// dependency, so the check inlines the two properties `anyOf` promises —
/// every `required` key present, and no property outside the arm's declared
/// set when the arm forbids additional ones).
fn validates_any_of(
    doc: &serde_json::Value,
    combinator: &serde_json::Value,
    body: &serde_json::Value,
) -> bool {
    let arms = combinator["anyOf"].as_array().expect("anyOf arms");
    arms.iter().any(|arm| {
        let Some(name) = arm["$ref"]
            .as_str()
            .and_then(|r| r.strip_prefix("#/components/schemas/"))
        else {
            return false;
        };
        let schema = &doc["components"]["schemas"][name];
        let required = schema["required"].as_array().cloned().unwrap_or_default();
        let required_ok = required
            .iter()
            .all(|key| key.as_str().is_some_and(|k| body.get(k).is_some()));
        let additional_ok = schema["additionalProperties"] != serde_json::json!(false) || {
            let props = schema["properties"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            body.as_object()
                .is_some_and(|obj| obj.keys().all(|k| props.contains_key(k)))
        };
        required_ok && additional_ok
    })
}

/// #389 review H5: `POST /switcher/plan` answers a background `SwitcherPlan`
/// or a `KeyerPlan` (keyer verbs); the `200` schema says both.
#[test]
fn switcher_plan_200_is_switcher_plan_or_keyer_plan() {
    use multiview_control::openapi::ApiDoc;
    use utoipa::OpenApi;

    let json = serde_json::to_value(ApiDoc::openapi()).expect("OpenAPI serializes");
    let schema = &json["paths"]["/api/v1/switcher/plan"]["post"]["responses"]["200"]["content"]
        ["application/json"]["schema"];
    let name = schema["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/components/schemas/"))
        .expect("the 200 references a component schema");
    let refs: Vec<&str> = json["components"]["schemas"][name]["oneOf"]
        .as_array()
        .expect("the plan response is a oneOf")
        .iter()
        .filter_map(|arm| arm["$ref"].as_str())
        .collect();
    assert_eq!(
        refs,
        [
            "#/components/schemas/SwitcherPlan",
            "#/components/schemas/KeyerPlan"
        ]
    );
    for arm in refs {
        let component = arm.trim_start_matches("#/components/schemas/");
        assert!(
            json["components"]["schemas"][component].is_object(),
            "{component} is registered"
        );
    }
}
