//! `GET /api/v1/sources/{id}/tally` (#1070): a contributor's own-source tally
//! stream. Snapshot on connect, push on change, heartbeat, `unknown` when the
//! readback is stale, per-object authorization for contributor sessions and
//! control-plane principals, and `ended` when the session ends.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::BTreeSet;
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
    /// 0 live, 1 ended, 2 revoked, 3 unavailable.
    state: AtomicU8,
}

impl ContributorAuthority for Sessions {
    fn authorize(&self, token: &str, source_id: &str) -> Result<(), ContributorReject> {
        if token != "ces1-phone" {
            return Err(ContributorReject::Unauthorized);
        }
        match self.state.load(Ordering::Acquire) {
            1 => return Err(ContributorReject::Ended("operator-ended")),
            2 => return Err(ContributorReject::Unauthorized),
            3 => return Err(ContributorReject::Unavailable),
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
        drawn: set(&[program]),
        me: Some(MeTally {
            preview: set(&[preview]),
            preview_source: preview.to_owned(),
            program_source: program.to_owned(),
            incoming: None,
        }),
        program_audio: set(&["phone", "cam1"]),
        known: set(&["phone", "cam1"]),
        ..TallyInputs::default()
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
    harness_on(sessions, SourceTallyBoard::new())
}

fn harness_on(
    sessions: &Arc<Sessions>,
    board: SourceTallyBoard,
) -> (support::Harness, Arc<SourceTallyBoard>) {
    let authority: Arc<dyn ContributorAuthority> = sessions.clone();
    let board = Arc::new(board);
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
    assert!(text.contains(r#"{"reason":"operator-ended"}"#), "{text}");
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

#[tokio::test]
async fn an_unavailable_authority_reads_unknown_and_keeps_the_stream() {
    let sessions = Arc::new(Sessions {
        state: AtomicU8::new(0),
    });
    let (h, board) = harness(&sessions);
    let _ = board.publish(&inputs("phone", "cam1"), Instant::now());
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", "ces1-phone"),
    )
    .await;
    let mut body = resp.into_body();
    let mut text = String::new();
    assert!(read_until(&mut body, &mut text, |t| !tallies(t).is_empty()).await);
    assert_eq!(tallies(&text)[0]["state"], "on_programme");
    sessions.state.store(3, Ordering::Release);
    // Three re-checks (every 2 s) unanswered: unknown, still open.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tallies(&text).len() < 2 && tokio::time::Instant::now() < deadline {
        let _ = read_until(&mut body, &mut text, |t| tallies(t).len() >= 2).await;
    }
    assert_eq!(tallies(&text)[1]["state"], "unknown", "{text}");
    assert!(!text.contains("event: ended"));
    // The authority answers again: the tally comes back.
    sessions.state.store(0, Ordering::Release);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tallies(&text).len() < 3 && tokio::time::Instant::now() < deadline {
        let _ = read_until(&mut body, &mut text, |t| tallies(t).len() >= 3).await;
    }
    assert_eq!(tallies(&text)[2]["state"], "on_programme", "{text}");
}

#[tokio::test]
async fn a_revoked_control_key_ends_its_open_stream() {
    let sessions = Arc::new(Sessions {
        state: AtomicU8::new(0),
    });
    let keys = Arc::new(std::sync::Mutex::new(None));
    let captured = Arc::clone(&keys);
    let authority: Arc<dyn ContributorAuthority> = sessions.clone();
    let h = harness_with(move |state| {
        *captured.lock().unwrap() = Some(Arc::clone(&state.api_keys));
        state.with_contributor_authority(authority)
    });
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", VIEWER_TOKEN),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let mut text = String::new();
    assert!(read_until(&mut body, &mut text, |t| t.contains("event: tally")).await);
    assert!(keys.lock().unwrap().as_ref().unwrap().revoke("viewer-key"));
    assert!(read_until(&mut body, &mut text, |t| t.contains("event: ended")).await);
    assert!(text.contains(r#"{"reason":"revoked"}"#), "{text}");
}

/// The per-holder limit (#1070 review item 4): a holder at its limit is
/// refused (429) a stream for a source it does not already stream; a
/// stream for one it does replaces its oldest one of that source, which
/// ends `replaced`. Other holders are not affected; a closed stream frees
/// its slot.
#[tokio::test]
async fn too_many_streams_for_one_holder_is_429() {
    let sessions = Arc::new(Sessions {
        state: AtomicU8::new(0),
    });
    let (h, _board) = harness(&sessions);
    let url = |s: &str| format!("/api/v1/sources/{s}/tally");
    let mut open = Vec::new();
    for source in ["phone", "cam1", "cam2", "cam3"] {
        let resp = send(&h.router, bearer(&url(source), VIEWER_TOKEN)).await;
        assert_eq!(resp.status(), StatusCode::OK);
        open.push(resp);
    }
    assert_eq!(
        open.len(),
        multiview_control::source_tally::STREAMS_PER_HOLDER
    );
    let resp = send(&h.router, bearer(&url("cam4"), VIEWER_TOKEN)).await;
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    // Another holder is not affected.
    let resp = send(&h.router, bearer(&url("phone"), "ces1-phone")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    // A closed stream frees its slot.
    drop(open.pop());
    let resp = send(&h.router, bearer(&url("cam4"), VIEWER_TOKEN)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    open.push(resp);
    assert_eq!(
        send(&h.router, bearer(&url("cam3"), VIEWER_TOKEN))
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

/// A contributor reconnecting before its old connections closed (it may
/// only read its own source) is not locked out: at its limit the newest
/// stream replaces the oldest (once that one is old enough), which ends
/// `replaced`, and the node still counts exactly the holder's limit.
#[tokio::test]
async fn a_reconnecting_contributor_replaces_its_oldest_stream() {
    let sessions = Arc::new(Sessions {
        state: AtomicU8::new(0),
    });
    let (h, board) = harness_on(
        &sessions,
        SourceTallyBoard::new().with_replace_min_age(Duration::ZERO),
    );
    let mut open = Vec::new();
    for _ in 0..multiview_control::source_tally::STREAMS_PER_HOLDER {
        let resp = send(
            &h.router,
            bearer("/api/v1/sources/phone/tally", "ces1-phone"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        open.push(resp.into_body());
    }
    let resp = send(
        &h.router,
        bearer("/api/v1/sources/phone/tally", "ces1-phone"),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK, "replaces, not 429");
    let mut text = String::new();
    assert!(read_until(&mut open[0], &mut text, |t| t.contains("event: ended")).await);
    assert!(text.contains(r#"{"reason":"replaced"}"#), "{text}");
    let mut other = String::new();
    assert!(read_until(&mut open[1], &mut other, |t| t.contains("event: tally")).await);
    assert!(!other.contains("event: ended"), "{other}");
    // The replaced slot was released at once; dropping its body releases
    // nothing twice.
    assert_eq!(
        board.open_streams(),
        multiview_control::source_tally::STREAMS_PER_HOLDER
    );
    drop(open.remove(0));
    tokio::task::yield_now().await;
    assert_eq!(
        board.open_streams(),
        multiview_control::source_tally::STREAMS_PER_HOLDER
    );
    drop(resp);
    drop(open);
    let deadline = Instant::now() + Duration::from_secs(2);
    while board.open_streams() != 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(board.open_streams(), 0, "every slot released once");
}

/// `replaced` is terminal; a client that reconnects on it anyway cannot
/// evict a stream younger than `REPLACE_MIN_AGE`: it gets 429.
#[tokio::test]
async fn a_young_stream_is_not_replaced_the_newcomer_gets_429() {
    let sessions = Arc::new(Sessions {
        state: AtomicU8::new(0),
    });
    let (h, board) = harness(&sessions);
    let mut open = Vec::new();
    for _ in 0..multiview_control::source_tally::STREAMS_PER_HOLDER {
        let resp = send(
            &h.router,
            bearer("/api/v1/sources/phone/tally", "ces1-phone"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        open.push(resp.into_body());
    }
    for _ in 0..5 {
        let resp = send(
            &h.router,
            bearer("/api/v1/sources/phone/tally", "ces1-phone"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(
        board.open_streams(),
        multiview_control::source_tally::STREAMS_PER_HOLDER
    );
    let mut text = String::new();
    assert!(read_until(&mut open[0], &mut text, |t| t.contains("event: tally")).await);
    assert!(!text.contains("event: ended"), "{text}");
}
