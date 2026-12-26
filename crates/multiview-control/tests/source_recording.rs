//! Arm, disarm and status of a source's own recording (#95).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use multiview_control::source_recording::{RecordingState, SourceRecorder, SourceRecordingView};
use serde_json::json;
use support::{
    body_json, get, harness_with, post_json, send, ADMIN_TOKEN, OPERATOR_TOKEN, SCOPED_TOKEN,
    VIEWER_TOKEN,
};

#[derive(Default)]
struct FakeRecorder {
    armed: Mutex<Vec<String>>,
    ended: Mutex<Vec<String>>,
    disk_takes: std::time::Duration,
}

impl SourceRecorder for FakeRecorder {
    fn arm(&self, source: &multiview_config::Source) -> Result<(), String> {
        if source.iso.is_none() {
            return Err("the source has no recording settings".to_owned());
        }
        std::thread::sleep(self.disk_takes);
        self.armed.lock().unwrap().push(source.id.clone());
        Ok(())
    }
    fn disarm(&self, id: &str) {
        self.ended.lock().unwrap().push(id.to_owned());
        self.armed.lock().unwrap().retain(|armed| armed != id);
    }
    fn status(&self, id: &str) -> SourceRecordingView {
        let mut view = SourceRecordingView::idle(id);
        if self.armed.lock().unwrap().iter().any(|armed| armed == id) {
            view.state = RecordingState::Waiting;
        }
        view
    }
}

fn harness(recorder: Option<Arc<FakeRecorder>>) -> support::Harness {
    let config: multiview_config::MultiviewConfig = serde_json::from_value(json!({
        "schema_version": 1,
        "canvas": {"width": 640, "height": 360, "fps": "25/1", "pixel_format": "nv12",
                   "background": "#000000", "color": {"profile": "sdr-bt709-limited"}},
        "layout": {"kind": "grid", "columns": ["1fr"], "rows": ["1fr"], "areas": ["a"]},
        "sources": [
            {"id": "plain", "kind": "bars"},
            {"id": "cam", "kind": "hls", "url": "https://example.test/i.m3u8",
             "iso": {"segment": {"duration_seconds": 60}, "retention": {"max_segments": 5},
                     "disk": {"min_free_gib": 1, "stop_at_pct": 90}}}
        ],
        "cells": [{"id": "cell", "area": "a", "source": {"input_id": "plain"}}],
        "outputs": []
    }))
    .expect("fixture config");
    let seeded = multiview_control::seed_resources(&config).expect("seed");
    harness_with(move |state| {
        let state = state.with_seeded_resources(seeded);
        match recorder {
            Some(recorder) => state.with_source_recorder(recorder),
            None => state,
        }
    })
}

const BASE: &str = "/api/v1/sources/cam/recording";

async fn post(h: &support::Harness, path: &str, token: &str) -> axum::response::Response {
    send(&h.router, post_json(path, token, &json!({}))).await
}

#[tokio::test]
async fn a_source_is_armed_and_disarmed() {
    let h = harness(Some(Arc::default()));
    let idle = body_json(send(&h.router, get(BASE, VIEWER_TOKEN)).await).await;
    assert_eq!(idle["state"], "idle");
    let armed = post(&h, &format!("{BASE}/arm"), OPERATOR_TOKEN).await;
    assert_eq!(armed.status(), StatusCode::ACCEPTED);
    assert_eq!(body_json(armed).await["state"], "waiting");
    let now = body_json(send(&h.router, get(BASE, VIEWER_TOKEN)).await).await;
    assert_eq!(now["state"], "waiting");
    let ended = post(&h, &format!("{BASE}/disarm"), OPERATOR_TOKEN).await;
    assert_eq!(ended.status(), StatusCode::ACCEPTED);
    assert_eq!(body_json(ended).await["state"], "idle");
}

#[tokio::test]
async fn a_refusal_gives_the_reason() {
    let h = harness(Some(Arc::default()));
    let refused = post(&h, "/api/v1/sources/plain/recording/arm", OPERATOR_TOKEN).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let problem = body_json(refused).await.to_string();
    assert!(problem.contains("no recording settings"), "{problem}");
    // A run that cannot record says that too, and has nothing recorded.
    let h = harness(None);
    let refused = post(&h, &format!("{BASE}/arm"), OPERATOR_TOKEN).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let idle = body_json(send(&h.router, get(BASE, VIEWER_TOKEN)).await).await;
    assert_eq!(idle["state"], "idle");
}

#[tokio::test]
async fn it_takes_the_right_to_that_source() {
    let recorder = Arc::new(FakeRecorder::default());
    let h = harness(Some(Arc::clone(&recorder)));
    for verb in ["arm", "disarm"] {
        let path = format!("{BASE}/{verb}");
        for token in [VIEWER_TOKEN, SCOPED_TOKEN] {
            assert_eq!(post(&h, &path, token).await.status(), StatusCode::FORBIDDEN);
        }
        let ghost = format!("/api/v1/sources/ghost/recording/{verb}");
        let missing = post(&h, &ghost, OPERATOR_TOKEN).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
    let read = send(&h.router, get(BASE, SCOPED_TOKEN)).await;
    assert_eq!(read.status(), StatusCode::FORBIDDEN);
    assert!(recorder.armed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn deleting_a_source_ends_its_recording() {
    let recorder = Arc::new(FakeRecorder::default());
    let h = harness(Some(Arc::clone(&recorder)));
    post(&h, &format!("{BASE}/arm"), OPERATOR_TOKEN).await;
    assert_eq!(recorder.armed.lock().unwrap().len(), 1);
    let found = send(&h.router, get("/api/v1/sources/cam", ADMIN_TOKEN)).await;
    let etag = support::etag(&found);
    let deleted = send(
        &h.router,
        support::delete_if_match("/api/v1/sources/cam", ADMIN_TOKEN, etag.as_deref()),
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    assert!(recorder.armed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_folder_that_does_not_answer_is_a_refusal_and_is_not_armed_later() {
    let recorder = Arc::new(FakeRecorder {
        disk_takes: std::time::Duration::from_secs(6),
        ..FakeRecorder::default()
    });
    let h = harness(Some(Arc::clone(&recorder)));
    let refused = post(&h, &format!("{BASE}/arm"), OPERATOR_TOKEN).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert_eq!(*recorder.ended.lock().unwrap(), ["cam"]);
}
