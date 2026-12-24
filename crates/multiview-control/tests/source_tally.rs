//! `GET /api/v1/sources/{id}/tally` (#1070): a contributor's own-source tally
//! stream. Snapshot on connect, push on change, heartbeat, `unknown` when the
//! readback is stale, per-object authorization for contributor sessions and
//! control-plane principals, and `ended` when the session ends.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use http_body_util::BodyExt;
use multiview_control::source_tally::{
    ContributorAuthority, ContributorReject, MeTally, SourceTallyBoard, SourceTallyState,
    TallyInputs,
};
use support::{get, harness_with, send, SCOPED_TOKEN, VIEWER_TOKEN};

/// A session store holding one contributor session `ces1-phone` for source
/// `phone`; its state can be flipped to ended or revoked mid-stream.
struct Sessions {
    /// 0 live, 1 ended, 2 revoked.
    state: AtomicU8,
}

impl ContributorAuthority for Sessions {
    fn authorize(&self, token: &str, source_id: &str) -> Result<(), ContributorReject> {
        if token != "ces1-phone" {
            return Err(ContributorReject::Unauthorized);
        }
        match self.state.load(Ordering::Acquire) {
            1 => return Err(ContributorReject::Ended),
            2 => return Err(ContributorReject::Unauthorized),
            _ => {}
        }
        if source_id == "phone" {
            Ok(())
        } else {
            Err(ContributorReject::Forbidden)
        }
    }
}

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| (*s).to_owned()).collect()
}

/// phone on PGM (with the M/E) or on PVW.
fn inputs(program: &str, preview: &str) -> TallyInputs {
    TallyInputs {
        engine_seen: Some(Instant::now()),
        canvas: std::collections::HashMap::default(),
        me: Some(MeTally {
            program: set(&[program]),
            preview: set(&[preview]),
            program_source: program.to_owned(),
            incoming: None,
        }),
        outputs: BTreeMap::new(),
        program_audio: set(&["phone", "cam1"]),
        known: set(&["phone", "cam1"]),
    }
}

fn bearer(path: &str, token: &str) -> axum::http::Request<axum::body::Body> {
    let mut request = get(path, token);
    request
        .headers_mut()
        .insert("accept", "text/event-stream".parse().unwrap());
    request
}

/// Read SSE text until `until` holds or the deadline passes.
async fn read_until(
    body: &mut axum::body::Body,
    text: &mut String,
    until: impl Fn(&str) -> bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while !until(text) {
        let Ok(frame) = tokio::time::timeout_at(deadline, body.frame()).await else {
            return false;
        };
        match frame {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    text.push_str(&String::from_utf8_lossy(data));
                }
            }
            _ => return true,
        }
    }
    true
}

fn tallies(text: &str) -> Vec<serde_json::Value> {
    text.split("\n\n")
        .filter(|chunk| chunk.contains("event: tally"))
        .filter_map(|chunk| {
            chunk
                .lines()
                .find_map(|l| l.strip_prefix("data: "))
                .map(|d| serde_json::from_str(d).unwrap())
        })
        .collect()
}

fn harness(sessions: &Arc<Sessions>) -> (support::Harness, Arc<SourceTallyBoard>) {
    let authority: Arc<dyn ContributorAuthority> = sessions.clone();
    let board = Arc::new(SourceTallyBoard::new());
    let shared = Arc::clone(&board);
    let h = harness_with(move |mut state| {
        state.source_tally = shared;
        state.with_contributor_authority(authority)
    });
    (h, board)
}

#[tokio::test]
async fn a_contributor_gets_a_snapshot_then_every_take_then_ended() {
    let sessions = Arc::new(Sessions {
        state: AtomicU8::new(0),
    });
    let (h, board) = harness(&sessions);
    let _ = board.publish(&inputs("cam1", "phone"), Instant::now());

    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", "ces1-phone"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()["content-type"].to_str().unwrap(),
        "text/event-stream"
    );
    let mut body = resp.into_body();
    let mut text = String::new();
    assert!(read_until(&mut body, &mut text, |t| t.contains("event: tally")).await);
    assert!(text.contains("retry: 2000"), "{text}");
    assert!(text.contains("id: 1"), "{text}");
    let first = &tallies(&text)[0];
    assert_eq!(first["source_id"], "phone");
    assert_eq!(first["state"], "on_preview");
    assert_eq!(first["audible"], false);

    // The take: phone to programme. Pushed, with the next id.
    let _ = board.publish(&inputs("phone", "cam1"), Instant::now());
    assert!(read_until(&mut body, &mut text, |t| tallies(t).len() >= 2).await);
    let second = &tallies(&text)[1];
    assert_eq!(second["state"], "on_programme");
    assert_eq!(second["audible"], true);
    assert_eq!(second["programmes"], serde_json::json!(["main"]));
    assert!(text.contains("id: 2"), "{text}");

    // Heartbeats keep coming while nothing changes.
    assert!(read_until(&mut body, &mut text, |t| t.contains(": hb")).await);

    // The readback goes stale: unknown, never a stale on_programme.
    let mut stale = inputs("phone", "cam1");
    stale.engine_seen = Instant::now().checked_sub(Duration::from_secs(3));
    let _ = board.publish(&stale, Instant::now());
    assert!(read_until(&mut body, &mut text, |t| tallies(t).len() >= 3).await);
    assert_eq!(tallies(&text)[2]["state"], "unknown");

    // The session ends: `ended`, then the stream closes.
    sessions.state.store(1, Ordering::Release);
    assert!(read_until(&mut body, &mut text, |t| t.contains("event: ended")).await);
    assert!(text.contains(r#"{"reason":"session_ended"}"#), "{text}");
    let deadline = Duration::from_secs(3);
    let mut closed = false;
    for _ in 0..10 {
        match tokio::time::timeout(deadline, body.frame()).await {
            Ok(None) => {
                closed = true;
                break;
            }
            Ok(Some(_)) => {}
            Err(_) => break,
        }
    }
    assert!(closed, "the stream closes after `ended`");
}

#[tokio::test]
async fn a_contributor_may_read_only_its_own_source() {
    let sessions = Arc::new(Sessions {
        state: AtomicU8::new(0),
    });
    let (h, board) = harness(&sessions);
    let _ = board.publish(&inputs("cam1", "phone"), Instant::now());
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/cam1/tally", "ces1-phone"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // An unknown or revoked session token is 401.
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", "ces1-other"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    sessions.state.store(2, Ordering::Release);
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", "ces1-phone"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // An ended session is 410 at open.
    sessions.state.store(1, Ordering::Release);
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", "ces1-phone"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::GONE);
}

#[tokio::test]
async fn control_plane_principals_are_authorized_per_object() {
    let sessions = Arc::new(Sessions {
        state: AtomicU8::new(0),
    });
    let (h, _board) = harness(&sessions);
    // A key scoped to another object may not read phone's tally.
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", SCOPED_TOKEN),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // An unscoped viewer may; with no readback yet it reads unknown.
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", VIEWER_TOKEN),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let mut text = String::new();
    assert!(read_until(&mut body, &mut text, |t| t.contains("event: tally")).await);
    assert_eq!(
        tallies(&text)[0],
        serde_json::to_value(multiview_control::source_tally::SourceTally::unknown(
            "phone"
        ))
        .unwrap()
    );
    assert_eq!(tallies(&text)[0]["state"], "unknown");
    let _ = SourceTallyState::Unknown;
    // No credential at all: 401.
    let resp = send(
        &h.router,
        axum::http::Request::get("/api/v1/sources/phone/tally")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}
