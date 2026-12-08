//! Scheduled fill refresh endpoints (issue #472): per-object authorization on
//! status, and runtime schedule registration rules.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod support;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use multiview_control::fill_refresh::{FillOwner, FillSource, FillSpec, FirstDue};
use multiview_control::player_load::LoadThen;
use multiview_control::{InMemoryMediaPlayerStore, ResourceInput, ResourceRepository};
use serde_json::json;
use std::sync::Arc;
use support::{body_json, get, harness_with, send, OPERATOR_TOKEN, SCOPED_TOKEN, VIEWER_TOKEN};

fn capture(fill: &str, player: &str) -> serde_json::Value {
    json!({"fill_id":fill,"target_player":player,"view":{"lat":-33.9,"lon":150.4,"zoom":8,"overlay":"radar","width":1280,"height":720,"fps":10,"frames":60,"public":true},"terms":{"accepted":true,"version":"windy-2023-09-01"}})
}
fn config_spec(fill: &str, player: &str) -> FillSpec {
    FillSpec {
        fill_id: fill.to_owned(),
        player: player.to_owned(),
        minutes: 5,
        then: LoadThen::Resume,
        body: serde_json::from_value(capture(fill, player)).unwrap(),
        owner: FillOwner::Declared,
        source: FillSource::Config,
    }
}
fn players(ids: &[&str]) -> InMemoryMediaPlayerStore {
    let players = InMemoryMediaPlayerStore::new();
    for id in ids {
        players
            .create(
                id,
                ResourceInput {
                    name: (*id).to_owned(),
                    body: json!({"id": id, "eof_policy": "loop"}),
                },
            )
            .unwrap();
    }
    players
}
/// The harness plus the state directory its schedule store lives in.
fn harness() -> (support::Harness, tempfile::TempDir) {
    harness_sourced(FillSource::Config)
}
/// "radar" -> vt-1 (config) plus "scoped-layout" -> vt-1 with `source`: the
/// scoped principal may touch fill `scoped-layout` and player
/// `scoped-layout`, but NOT the existing schedule's player `vt-1`.
fn harness_sourced(source: FillSource) -> (support::Harness, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join(multiview_control::fill_refresh::STORE_FILE);
    let players = InMemoryMediaPlayerStore::new();
    for id in ["vt-1", "scoped-layout"] {
        players
            .create(
                id,
                ResourceInput {
                    name: id.to_owned(),
                    body: json!({"id": id, "eof_policy": "loop"}),
                },
            )
            .unwrap();
    }
    let players: Arc<dyn ResourceRepository> = Arc::new(players);
    let h = harness_with(move |state| {
        state.fill_refresh.with_core(|core| {
            core.attach_store(store, 1_800_000_000, &|_| Ok(()));
            core.upsert(
                config_spec("radar", "vt-1"),
                1_800_000_000,
                FirstDue::NextSlot,
            )
            .unwrap();
            // Fill id in the scoped allowlist, player outside it.
            let mut scoped = config_spec("scoped-layout", "vt-1");
            scoped.source = source;
            if source == FillSource::Api {
                scoped.owner = FillOwner::Key("operator-key".to_owned());
            }
            core.upsert(scoped, 1_800_000_000, FirstDue::NextSlot)
                .unwrap();
        });
        state.with_media_player_store(players)
    });
    (h, dir)
}
fn request(
    method: &str,
    path: &str,
    token: &str,
    body: Option<&serde_json::Value>,
) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    match body {
        Some(b) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

#[tokio::test]
async fn status_is_object_authorized_on_fill_and_player() {
    let (h, _dir) = harness();
    let r = send(&h.router, get("/api/v1/media/fills/refresh", VIEWER_TOKEN)).await;
    assert_eq!(r.status(), StatusCode::OK);
    let all = body_json(r).await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    let radar = &all[0];
    assert_eq!(radar["fill_id"], "radar");
    assert_eq!(radar["in_flight"], false);
    assert_eq!(radar["source"], "config");
    assert_eq!(radar["during_refresh"], "play_last");
    assert!(radar["next_due"].is_string());
    assert!(radar["last_error"].is_null());

    // A scoped principal sees neither row: "radar" is outside its allowlist,
    // and "scoped-layout" targets a player outside it.
    let r = send(&h.router, get("/api/v1/media/fills/refresh", SCOPED_TOKEN)).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body_json(r).await, json!([]));
    let r = send(
        &h.router,
        get("/api/v1/media/fills/radar/refresh", SCOPED_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = send(
        &h.router,
        get("/api/v1/media/fills/scoped-layout/refresh", SCOPED_TOKEN),
    )
    .await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "foreign player is indistinguishable from absent"
    );
    let r = send(
        &h.router,
        get("/api/v1/media/fills/radar/refresh", VIEWER_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = send(
        &h.router,
        get("/api/v1/media/fills/none/refresh", VIEWER_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // reason: one linear walk of the registration contract
async fn runtime_schedule_registration_rules() {
    let (h, _dir) = harness();
    let ok = json!({"minutes": 10, "capture": capture("vt-1-fill", "vt-1")});
    // Viewer and scoped principals cannot register.
    for token in [VIEWER_TOKEN, SCOPED_TOKEN] {
        let r = send(
            &h.router,
            request(
                "PUT",
                "/api/v1/media/fills/vt-1-fill/refresh",
                token,
                Some(&ok),
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
    }
    // Body identity must match the path.
    let r = send(
        &h.router,
        request(
            "PUT",
            "/api/v1/media/fills/other/refresh",
            OPERATOR_TOKEN,
            Some(&ok),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // Interval bounds.
    let bad = json!({"minutes": 0, "capture": capture("vt-1-fill", "vt-1")});
    let r = send(
        &h.router,
        request(
            "PUT",
            "/api/v1/media/fills/vt-1-fill/refresh",
            OPERATOR_TOKEN,
            Some(&bad),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // Unknown player.
    let unknown = json!({"minutes": 10, "capture": capture("x", "vt-missing")});
    let r = send(
        &h.router,
        request(
            "PUT",
            "/api/v1/media/fills/x/refresh",
            OPERATOR_TOKEN,
            Some(&unknown),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    // Config-declared fills are edited through config, not this API.
    let cfg = json!({"minutes": 10, "capture": capture("radar", "vt-1")});
    let r = send(
        &h.router,
        request(
            "PUT",
            "/api/v1/media/fills/radar/refresh",
            OPERATOR_TOKEN,
            Some(&cfg),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let r = send(
        &h.router,
        request(
            "DELETE",
            "/api/v1/media/fills/radar/refresh",
            OPERATOR_TOKEN,
            None,
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);

    let r = send(
        &h.router,
        request(
            "PUT",
            "/api/v1/media/fills/vt-1-fill/refresh",
            OPERATOR_TOKEN,
            Some(&ok),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let st = body_json(r).await;
    assert_eq!(st["source"], "api");
    assert_eq!(st["minutes"], 10);
    assert_eq!(st["then"], "resume");
    assert_eq!(st["in_flight"], false);
    let r = send(
        &h.router,
        request(
            "DELETE",
            "/api/v1/media/fills/vt-1-fill/refresh",
            VIEWER_TOKEN,
            None,
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = send(
        &h.router,
        request(
            "DELETE",
            "/api/v1/media/fills/vt-1-fill/refresh",
            OPERATOR_TOKEN,
            None,
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let r = send(
        &h.router,
        get("/api/v1/media/fills/vt-1-fill/refresh", OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn put_and_delete_never_reach_a_schedule_whose_player_is_unauthorized() {
    for source in [FillSource::Api, FillSource::Config] {
        let (h, _dir) = harness_sourced(source);
        // The caller is authorized for the fill id AND the player it names,
        // but the existing schedule targets vt-1, outside its scope.
        let hijack = json!({"minutes": 1, "capture": capture("scoped-layout", "scoped-layout")});
        let r = send(
            &h.router,
            request(
                "PUT",
                "/api/v1/media/fills/scoped-layout/refresh",
                SCOPED_TOKEN,
                Some(&hijack),
            ),
        )
        .await;
        assert_eq!(
            r.status(),
            StatusCode::NOT_FOUND,
            "{source:?}: same as absent, no 409 existence leak"
        );
        let r = send(
            &h.router,
            request(
                "DELETE",
                "/api/v1/media/fills/scoped-layout/refresh",
                SCOPED_TOKEN,
                None,
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{source:?}");
        // Unchanged: still targets vt-1 at its original interval.
        let r = send(
            &h.router,
            get("/api/v1/media/fills/scoped-layout/refresh", OPERATOR_TOKEN),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        let st = body_json(r).await;
        assert_eq!(st["player"], "vt-1", "{source:?}");
        assert_eq!(st["minutes"], 5, "{source:?}");
    }
}

#[tokio::test]
async fn status_reports_whether_a_schedule_survives_restart() {
    let (h, _dir) = harness();
    let ok = json!({"minutes": 3, "capture": capture("fresh", "vt-1")});
    let r = send(
        &h.router,
        request(
            "PUT",
            "/api/v1/media/fills/fresh/refresh",
            OPERATOR_TOKEN,
            Some(&ok),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let st = body_json(r).await;
    assert_eq!(st["persistent"], true, "an API schedule is durable");
    assert_eq!(st["update_pending"], false);
    let r = send(
        &h.router,
        get("/api/v1/media/fills/radar/refresh", OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(body_json(r).await["persistent"], true);
}

/// mda001, 2026-12-09: a restart dropped the Windy schedule registered over
/// HTTP. With a state directory, PUT and DELETE are durable.
#[tokio::test]
async fn api_schedules_put_and_delete_over_http_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join(multiview_control::fill_refresh::STORE_FILE);
    let path = store.clone();
    let h = harness_with(move |state| {
        state
            .fill_refresh
            .with_core(|core| core.attach_store(path, 1_800_000_000, &|_| Ok(())));
        let players: Arc<dyn ResourceRepository> = Arc::new(players(&["vt-1"]));
        state.with_media_player_store(players)
    });
    for fill in ["keep", "drop"] {
        let body = json!({"minutes": 5, "capture": capture(fill, "vt-1")});
        let r = send(
            &h.router,
            request(
                "PUT",
                &format!("/api/v1/media/fills/{fill}/refresh"),
                OPERATOR_TOKEN,
                Some(&body),
            ),
        )
        .await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(body_json(r).await["persistent"], true);
    }
    let r = send(
        &h.router,
        request(
            "DELETE",
            "/api/v1/media/fills/drop/refresh",
            OPERATOR_TOKEN,
            None,
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    // "Restart": a fresh scheduler over the same state directory.
    let mut after = multiview_control::fill_refresh::Scheduler::default();
    after.attach_store(store, 1_800_000_000 + 3_600, &|_| Ok(()));
    let ids: Vec<_> = after.status().into_iter().map(|s| s.fill_id).collect();
    assert_eq!(ids, ["keep"]);
    let st = &after.status()[0];
    assert_eq!(st.player, "vt-1");
    assert_eq!(st.source, FillSource::Api);
    assert!(st.persistent);
}

/// No state directory: an API schedule would be lost at the next restart, so
/// it is refused instead of accepted memory-only.
#[tokio::test]
async fn api_schedules_are_refused_when_they_cannot_be_persisted() {
    let h = harness_with(|state| {
        let players: Arc<dyn ResourceRepository> = Arc::new(players(&["vt-1"]));
        state.with_media_player_store(players)
    });
    let body = json!({"minutes": 5, "capture": capture("fresh", "vt-1")});
    let r = send(
        &h.router,
        request(
            "PUT",
            "/api/v1/media/fills/fresh/refresh",
            OPERATOR_TOKEN,
            Some(&body),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let r = send(
        &h.router,
        get("/api/v1/media/fills/refresh", OPERATOR_TOKEN),
    )
    .await;
    assert_eq!(body_json(r).await, json!([]));
}

/// A body a run would refuse (here: zero width, odd height) is refused at
/// PUT, so it is never stored and replayed every interval.
#[tokio::test]
async fn put_refuses_a_capture_view_a_run_would_refuse() {
    let (h, dir) = harness();
    let mut body = capture("bad", "vt-1");
    body["view"]["width"] = json!(0);
    body["view"]["height"] = json!(721);
    let r = send(
        &h.router,
        request(
            "PUT",
            "/api/v1/media/fills/bad/refresh",
            OPERATOR_TOKEN,
            Some(&json!({"minutes": 5, "capture": body})),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let store = dir.path().join(multiview_control::fill_refresh::STORE_FILE);
    let text = std::fs::read_to_string(store).unwrap_or_default();
    assert!(!text.contains("\"bad\""), "an invalid body is never stored");
}

/// A stored body that no longer validates (a tampered or older-release
/// record), or whose player is gone, is refused by the live boot check.
#[test]
fn restore_check_refuses_an_invalid_capture_view_or_a_missing_player() {
    let mut verdicts = None;
    let _h = harness_with(|state| {
        let players: Arc<dyn ResourceRepository> = Arc::new(players(&["vt-1"]));
        let state = state.with_media_player_store(players);
        {
            let check = multiview_control::fill_refresh::restore_check(&state);
            let mut bad = capture("radar", "vt-1");
            bad["view"]["width"] = json!(0);
            let bad = FillSpec {
                body: serde_json::from_value(bad).unwrap(),
                ..config_spec("radar", "vt-1")
            };
            verdicts = Some((
                check(&bad),
                check(&config_spec("radar", "vt-gone")),
                check(&config_spec("radar", "vt-1")),
            ));
        }
        state
    });
    let (bad, gone, good) = verdicts.unwrap();
    assert!(bad.unwrap_err().contains("capture body"));
    assert!(gone.unwrap_err().contains("vt-gone"));
    // A valid body on a run with no known canvas cadence still restores: that
    // is a runtime condition reported on each run, not a bad record.
    good.unwrap();
}
