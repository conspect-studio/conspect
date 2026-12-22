//! The Cast **session actor** (DEV-D2, ADR-M011) driven socket-free over the
//! scripted channel seam: connect → CONNECT → LAUNCH `CC1AD845` → CONNECT to
//! the app transport → LOAD; heartbeat PING every 10 s with the session dead
//! after 20 s without inbound traffic and 5 s reconnect retries; re-LOAD on
//! media IDLE; "preempted" surfaced (never fought) when another sender takes
//! the device; receiver-namespace volume/stop controls. The lifecycle states
//! it publishes are exactly the DEV-A3 `DeviceLifecycle` outputs.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    // Test prose names lifecycle states in plain caps (ONLINE/DEGRADED) and
    // protocol verbs (LOAD/PING) for readability.
    clippy::doc_markdown,
    // Test helpers take owned `serde_json::Value`s for terse call sites.
    clippy::needless_pass_by_value
)]

use std::sync::Arc;
use std::time::Duration;

use multiview_control::devices::cast::media::{CastMediaTarget, HlsSegmentFormat};
use multiview_control::devices::cast::protocol::{
    CastFrame, NS_CONNECTION, NS_HEARTBEAT, NS_MEDIA, NS_RECEIVER, PLATFORM_RECEIVER_ID, SENDER_ID,
};
use multiview_control::devices::cast::session::{
    CastSessionActor, CastSessionConfig, ScriptedChannel, ScriptedConnector, ScriptedInbound,
    SentFrames,
};
use multiview_control::devices::{
    DeviceBroadcaster, DeviceStatusRegistry, PollerControl, PollerStep,
};
use multiview_control::EngineStateSnapshot;
use multiview_engine::EnginePublisher;
use multiview_events::{DeviceState, Event};

/// The media target every test session LOADs.
fn media() -> CastMediaTarget {
    CastMediaTarget {
        url: "http://192.0.2.7:8080/hls/program/program.m3u8".to_owned(),
        format: HlsSegmentFormat::MpegTs,
    }
}

/// Build the broadcaster + the engine publisher (to subscribe to events).
fn broadcaster() -> (
    Arc<EnginePublisher<EngineStateSnapshot, Event>>,
    DeviceBroadcaster,
) {
    let engine = Arc::new(EnginePublisher::new(64));
    let status = Arc::new(DeviceStatusRegistry::new());
    let b = DeviceBroadcaster::new(Arc::clone(&engine), status);
    (engine, b)
}

/// An inbound frame from the device.
fn from_device(namespace: &str, payload: serde_json::Value) -> CastFrame {
    CastFrame {
        namespace: namespace.to_owned(),
        source: PLATFORM_RECEIVER_ID.to_owned(),
        destination: SENDER_ID.to_owned(),
        payload: payload.to_string(),
    }
}

/// A RECEIVER_STATUS carrying the Default Media Receiver app on transport
/// `t-1` / session `s-1`.
fn receiver_status_with_app() -> CastFrame {
    from_device(
        NS_RECEIVER,
        serde_json::json!({
            "type": "RECEIVER_STATUS",
            "requestId": 0,
            "status": { "applications": [{
                "appId": "CC1AD845",
                "sessionId": "s-1",
                "transportId": "t-1",
                "displayName": "Default Media Receiver"
            }] }
        }),
    )
}

/// A RECEIVER_STATUS with **no** applications: our app is gone and nothing
/// else is running (app idle-kill/crash — NOT a preemption).
fn receiver_status_without_app() -> CastFrame {
    from_device(
        NS_RECEIVER,
        serde_json::json!({ "type": "RECEIVER_STATUS", "requestId": 0, "status": {} }),
    )
}

/// A RECEIVER_STATUS carrying `app_id` running as `session_id` on
/// `transport_id` (another sender's app, or another session of ours).
fn receiver_status_with(app_id: &str, session_id: &str, transport_id: &str) -> CastFrame {
    from_device(
        NS_RECEIVER,
        serde_json::json!({
            "type": "RECEIVER_STATUS",
            "requestId": 0,
            "status": { "applications": [{
                "appId": app_id,
                "sessionId": session_id,
                "transportId": transport_id,
                "displayName": "Some App"
            }] }
        }),
    )
}

/// A RECEIVER_STATUS carrying only the receiver's idle screen (the backdrop
/// real hardware launches when an app dies): "nothing else running".
fn receiver_status_idle_screen_only() -> CastFrame {
    from_device(
        NS_RECEIVER,
        serde_json::json!({
            "type": "RECEIVER_STATUS",
            "requestId": 0,
            "status": { "applications": [{
                "appId": "E8C28D3C",
                "sessionId": "s-idle",
                "transportId": "t-idle",
                "displayName": "Backdrop",
                "isIdleScreen": true
            }] }
        }),
    )
}

/// A MEDIA_STATUS in `player_state` (optionally with an idle reason).
fn media_status(player_state: &str, idle_reason: Option<&str>) -> CastFrame {
    let mut entry = serde_json::json!({ "mediaSessionId": 1, "playerState": player_state });
    if let Some(reason) = idle_reason {
        entry["idleReason"] = serde_json::Value::String(reason.to_owned());
    }
    from_device(
        NS_MEDIA,
        serde_json::json!({ "type": "MEDIA_STATUS", "requestId": 0, "status": [entry] }),
    )
}

/// A MEDIA_STATUS for an explicit `media_session_id` (foreign-session tests
/// use ids other than the `1` the establishment adopts).
fn media_status_for(media_session_id: i64, player_state: &str) -> CastFrame {
    from_device(
        NS_MEDIA,
        serde_json::json!({
            "type": "MEDIA_STATUS",
            "requestId": 0,
            "status": [{ "mediaSessionId": media_session_id, "playerState": player_state }]
        }),
    )
}

/// A MEDIA_STATUS with an **empty** status array: the media session vanished
/// receiver-side without a final IDLE.
fn empty_media_status() -> CastFrame {
    from_device(
        NS_MEDIA,
        serde_json::json!({ "type": "MEDIA_STATUS", "requestId": 0, "status": [] }),
    )
}

/// A media-namespace LOAD_FAILED (the receiver rejected our LOAD).
fn load_failed() -> CastFrame {
    from_device(
        NS_MEDIA,
        serde_json::json!({ "type": "LOAD_FAILED", "requestId": 2 }),
    )
}

/// The connection-namespace CLOSE (the app transport went away).
fn close_connection() -> CastFrame {
    from_device(NS_CONNECTION, serde_json::json!({ "type": "CLOSE" }))
}

/// Drain `events` and report whether a `device.error` naming a preemption
/// rode the lossless lane for `device_id`.
fn saw_preempted_error(
    events: &mut multiview_engine::EventSubscription<Event>,
    device_id: &str,
) -> bool {
    let mut saw = false;
    while let Ok(envelope) = events.try_recv() {
        if let Event::DeviceError(e) = &*envelope.event {
            if e.device_id == device_id && e.message.contains("preempted") {
                saw = true;
            }
        }
    }
    saw
}

/// The payload `type` tokens of the frames sent on a channel, in order.
fn sent_types(sent: &SentFrames) -> Vec<(String, String)> {
    sent.lock()
        .expect("sent log lock")
        .iter()
        .map(|f| {
            let body: serde_json::Value =
                serde_json::from_str(&f.payload).expect("sent payload is JSON");
            (
                f.namespace.clone(),
                body["type"].as_str().unwrap_or("?").to_owned(),
            )
        })
        .collect()
}

/// Count the sent frames whose payload `type` equals `kind`.
fn count_sent(sent: &SentFrames, kind: &str) -> usize {
    sent_types(sent)
        .into_iter()
        .filter(|(_, t)| t == kind)
        .count()
}

#[tokio::test]
async fn connect_step_runs_connect_launch_load_in_order() {
    let (_engine, b) = broadcaster();
    let (channel, sent) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        // Queued behind the establishment: the first media status report.
        ScriptedInbound::Frame(media_status("PLAYING", None)),
    ]);
    let connector = ScriptedConnector::new(vec![channel]);
    let mut actor = CastSessionActor::new(
        "cast-1",
        connector,
        "[2001:db8::20]:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );

    assert_eq!(actor.state(), DeviceState::Adopting, "starts ADOPTING");
    let step = actor.connect_step().await;
    assert_eq!(step, PollerStep::Online, "established session is ONLINE");
    assert_eq!(actor.state(), DeviceState::Online);

    // The exact ADR-M011 establishment sequence, in order: virtual CONNECT to
    // the platform receiver → LAUNCH the Default Media Receiver → CONNECT to
    // the app's transport → LOAD the HLS rendition.
    let types = sent_types(&sent);
    assert_eq!(
        types,
        vec![
            (NS_CONNECTION.to_owned(), "CONNECT".to_owned()),
            (NS_RECEIVER.to_owned(), "LAUNCH".to_owned()),
            (NS_CONNECTION.to_owned(), "CONNECT".to_owned()),
            (NS_MEDIA.to_owned(), "LOAD".to_owned()),
        ]
    );
    // The app-transport CONNECT and the LOAD address the app, not the platform.
    let frames = sent.lock().expect("sent log lock").clone();
    assert_eq!(frames[2].destination, "t-1");
    assert_eq!(frames[3].destination, "t-1");

    // Until a MEDIA_STATUS arrives the published mode is the honest "loading".
    let status = actor.published_status().expect("a published status");
    assert_eq!(status.state, DeviceState::Online);
    assert_eq!(status.mode.as_deref(), Some("loading"));

    // The first MEDIA_STATUS maps the player state onto the conflated status.
    let step = actor.pump_step().await;
    assert_eq!(step, PollerStep::Online);
    let status = actor.published_status().expect("a published status");
    assert_eq!(status.mode.as_deref(), Some("playing"));
}

#[tokio::test]
async fn connect_refused_is_unreachable() {
    let (_engine, b) = broadcaster();
    // No scripted channels: every connect attempt is refused.
    let connector = ScriptedConnector::new(vec![]);
    let mut actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let step = actor.connect_step().await;
    assert_eq!(step, PollerStep::Unreachable);
    assert_eq!(actor.state(), DeviceState::Unreachable);
}

#[tokio::test]
async fn launch_error_is_a_device_fault() {
    let (_engine, b) = broadcaster();
    let (channel, _sent) = ScriptedChannel::new(vec![ScriptedInbound::Frame(from_device(
        NS_RECEIVER,
        serde_json::json!({ "type": "LAUNCH_ERROR", "reason": "NOT_FOUND" }),
    ))]);
    let connector = ScriptedConnector::new(vec![channel]);
    let mut actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let step = actor.connect_step().await;
    assert_eq!(step, PollerStep::Degraded, "launch refused = device fault");
    assert_eq!(actor.state(), DeviceState::Degraded);
}

#[tokio::test(start_paused = true)]
async fn heartbeat_pings_and_expiry_reconnects() {
    let (_engine, b) = broadcaster();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let (ch2, sent2) = ScriptedChannel::new(vec![
        // The reconnect asks GET_STATUS first; the receiver idled our app
        // out during the outage (nothing running), so it re-establishes.
        ScriptedInbound::Frame(receiver_status_without_app()),
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1, ch2]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "[2001:db8::20]:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    // After the first channel goes silent: PINGs ride every 10 s, the session
    // is declared dead 20 s after the last inbound traffic, the reconnect
    // retries 5 s later and re-establishes (LAUNCH + LOAD again).
    tokio::time::sleep(Duration::from_secs(40)).await;

    assert!(
        count_sent(&sent1, "PING") >= 1,
        "PINGs ride the first channel every 10 s: {:?}",
        sent_types(&sent1)
    );
    assert_eq!(
        connects.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the dead session reconnected exactly once"
    );
    assert_eq!(count_sent(&sent2, "LAUNCH"), 1, "re-LAUNCH on reconnect");
    assert_eq!(count_sent(&sent2, "LOAD"), 1, "re-LOAD on reconnect");
    assert_eq!(
        status.state("cast-1"),
        Some(DeviceState::Online),
        "re-established session is ONLINE again"
    );
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn media_idle_reloads_after_the_reload_delay() {
    let (_engine, b) = broadcaster();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Frame(media_status("IDLE", Some("ERROR"))),
        // The re-LOAD answer arrives well after the (5 s) reload delay.
        ScriptedInbound::Wait(Duration::from_secs(8)),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1]);
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    // Shortly after the IDLE lands: DEGRADED, mode "idle", and only the
    // original LOAD so far (the supervisor waits the reload delay).
    tokio::time::sleep(Duration::from_secs(3)).await;
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(snapshot.state, DeviceState::Degraded, "IDLE degrades");
    assert_eq!(snapshot.mode.as_deref(), Some("idle"));
    assert_eq!(count_sent(&sent1, "LOAD"), 1);

    // After the reload delay the supervisor re-LOADs; the next PLAYING
    // recovers the session to ONLINE.
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(count_sent(&sent1, "LOAD"), 2, "re-LOAD on IDLE");
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(snapshot.state, DeviceState::Online);
    assert_eq!(snapshot.mode.as_deref(), Some("playing"));
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn preemption_is_surfaced_and_never_fought() {
    let (engine, b) = broadcaster();
    let mut events = engine.subscribe();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        // Another sender took the device: a foreign app replaced ours in
        // the status (our session id is gone, theirs is running).
        ScriptedInbound::Frame(receiver_status_with("DEADBEEF", "s-9", "t-9")),
        ScriptedInbound::Hang,
    ]);
    // The post-preemption reconnect (after the heartbeat dies on the silent
    // channel) only re-establishes the management channel — it must NOT
    // re-LAUNCH/re-LOAD over the other sender's session.
    let (ch2, sent2) = ScriptedChannel::new(vec![ScriptedInbound::Hang]);
    let connector = ScriptedConnector::new(vec![ch1, ch2]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        status.state("cast-1"),
        Some(DeviceState::Degraded),
        "preempted session is DEGRADED (the channel is up, the media is not ours)"
    );
    // Exactly the original LAUNCH/LOAD — we never fight the other sender.
    assert_eq!(count_sent(&sent1, "LAUNCH"), 1);
    assert_eq!(count_sent(&sent1, "LOAD"), 1);

    // A `device.error` naming the preemption rode the lossless lane.
    let mut saw_preempted = false;
    while let Ok(envelope) = events.try_recv() {
        if let Event::DeviceError(e) = &*envelope.event {
            if e.device_id == "cast-1" && e.message.contains("preempted") {
                saw_preempted = true;
            }
        }
    }
    assert!(saw_preempted, "device.error surfaces the preemption");

    // Ride past the heartbeat expiry: the reconnect re-establishes the
    // channel but stays hands-off (no LAUNCH/LOAD) and remains DEGRADED.
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        count_sent(&sent2, "LAUNCH"),
        0,
        "never re-LAUNCH after preemption"
    );
    assert_eq!(
        count_sent(&sent2, "LOAD"),
        0,
        "never re-LOAD after preemption"
    );
    assert_eq!(status.state("cast-1"), Some(DeviceState::Degraded));
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn stop_control_stops_the_receiver_app_and_exits() {
    let (_engine, b) = broadcaster();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1]);
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert!(handle.try_dispatch(PollerControl::StopCast));
    let task = handle.into_join_handle();
    // The actor STOPs the receiver app and exits voluntarily (the task
    // completes — it is not aborted).
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the actor exits after StopCast")
        .expect("the actor exits cleanly, not by abort");
    let frames = sent1.lock().expect("sent log lock").clone();
    let stop = frames
        .iter()
        .find(|f| f.payload.contains("\"STOP\""))
        .expect("a receiver STOP was sent");
    assert_eq!(stop.namespace, NS_RECEIVER);
    let body: serde_json::Value = serde_json::from_str(&stop.payload).expect("STOP body");
    assert_eq!(body["sessionId"], "s-1", "STOP names the receiver session");
}

#[tokio::test(start_paused = true)]
async fn volume_control_rides_the_receiver_namespace() {
    let (_engine, b) = broadcaster();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1]);
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert!(handle.try_dispatch(PollerControl::SetVolume { percent: 42 }));
    tokio::time::sleep(Duration::from_secs(1)).await;

    let frames = sent1.lock().expect("sent log lock").clone();
    let set = frames
        .iter()
        .find(|f| f.payload.contains("SET_VOLUME"))
        .expect("a SET_VOLUME was sent");
    assert_eq!(set.namespace, NS_RECEIVER);
    let body: serde_json::Value = serde_json::from_str(&set.payload).expect("SET_VOLUME body");
    let level = body["volume"]["level"].as_f64().expect("a unit level");
    assert!((level - 0.42).abs() < 1e-9, "42% = level 0.42, got {level}");
    drop(handle);
}

// ---------------------------------------------------------------------------
// Adversarial-review findings (DEV-D2): failed LOADs must be visible (F1),
// preemption identity keys on session ids — never the app id (F2), and a
// reconnect asks GET_STATUS before touching the receiver (F3).
// ---------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn paired_rejections_back_off_then_stop_until_explicit_restart() {
    let (_engine, b) = broadcaster();
    let mut script = vec![ScriptedInbound::Frame(receiver_status_with_app())];
    for _ in 0..4 {
        script.push(ScriptedInbound::Frame(load_failed()));
        script.push(ScriptedInbound::Frame(media_status("IDLE", Some("ERROR"))));
        // A reload cancels the scripted receive and advances to the next reply.
        script.push(ScriptedInbound::Wait(Duration::from_secs(100)));
    }
    let (channel, sent) = ScriptedChannel::new(script);
    let connector = ScriptedConnector::new(vec![channel]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let handle = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig {
            ping_interval: Duration::from_secs(50),
            pong_timeout: Duration::from_secs(150),
            ..CastSessionConfig::default()
        },
    )
    .with_receiver_ladder()
    .spawn();
    for (delay, count) in [(4, 1), (2, 2), (8, 2), (2, 3), (18, 3), (2, 4), (60, 4)] {
        tokio::time::sleep(Duration::from_secs(delay)).await;
        assert_eq!(count_sent(&sent, "LOAD"), count);
    }
    let snapshot = status.snapshot("cast-1").unwrap();
    assert_eq!(snapshot.state, DeviceState::Degraded);
    assert_eq!(snapshot.mode.as_deref(), Some("load-failed"));
    assert_eq!(count_sent(&sent, "PING"), 1);
    assert_eq!(connects.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(handle.try_dispatch(PollerControl::StopCast));
    tokio::task::yield_now().await;
    assert_eq!(count_sent(&sent, "STOP"), 1);
}

#[tokio::test(start_paused = true)]
async fn load_failed_degrades_and_schedules_a_bounded_reload() {
    let (_engine, b) = broadcaster();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        // The receiver answers PINGs but rejects the LOAD: without a typed
        // decode the session would sit ONLINE/"loading" with a blank TV.
        ScriptedInbound::Frame(load_failed()),
        // The re-LOAD's answer arrives well after the (5 s) reload delay.
        ScriptedInbound::Wait(Duration::from_secs(8)),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1]);
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    // Shortly after the rejection: DEGRADED with an honest mode, and only
    // the original LOAD so far (the supervisor waits the reload delay —
    // an instantly-failing rendition must not drive a LOAD storm).
    tokio::time::sleep(Duration::from_secs(3)).await;
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(
        snapshot.state,
        DeviceState::Degraded,
        "LOAD_FAILED degrades"
    );
    assert_eq!(snapshot.mode.as_deref(), Some("load-failed"));
    assert_eq!(count_sent(&sent1, "LOAD"), 1);

    // After the reload delay the supervisor re-LOADs; the next PLAYING
    // recovers the session to ONLINE.
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(count_sent(&sent1, "LOAD"), 2, "re-LOAD on LOAD_FAILED");
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(snapshot.state, DeviceState::Online);
    assert_eq!(snapshot.mode.as_deref(), Some("playing"));
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn vanished_media_session_schedules_a_reload() {
    let (_engine, b) = broadcaster();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        // The media session is torn down receiver-side without a final
        // IDLE: the post-LOAD MEDIA_STATUS carries an empty status array.
        ScriptedInbound::Frame(empty_media_status()),
        ScriptedInbound::Wait(Duration::from_secs(8)),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1]);
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(3)).await;
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(
        snapshot.state,
        DeviceState::Degraded,
        "a vanished media session degrades"
    );
    assert_eq!(snapshot.mode.as_deref(), Some("no-media"));
    assert_eq!(count_sent(&sent1, "LOAD"), 1);

    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_eq!(
        count_sent(&sent1, "LOAD"),
        2,
        "re-LOAD on a vanished media session"
    );
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(snapshot.state, DeviceState::Online);
    assert_eq!(snapshot.mode.as_deref(), Some("playing"));
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn app_death_with_nothing_running_relaunches() {
    let (engine, b) = broadcaster();
    let mut events = engine.subscribe();
    let (ch1, _sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        // Our app died (idle-kill/crash) and NOTHING replaced it: that is
        // not a preemption — the spec mandates re-LAUNCH + re-LOAD.
        ScriptedInbound::Frame(receiver_status_without_app()),
        ScriptedInbound::Hang,
    ]);
    let (ch2, sent2) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1, ch2]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(
        connects.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the dead app drives a re-establishment"
    );
    assert_eq!(count_sent(&sent2, "LAUNCH"), 1, "re-LAUNCH after app death");
    assert_eq!(count_sent(&sent2, "LOAD"), 1, "re-LOAD after app death");
    assert_eq!(
        status.state("cast-1"),
        Some(DeviceState::Online),
        "the re-established session is ONLINE again"
    );
    assert!(
        !saw_preempted_error(&mut events, "cast-1"),
        "app death with nothing running is NOT a preemption"
    );
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn app_death_leaving_the_idle_screen_relaunches() {
    let (engine, b) = broadcaster();
    let mut events = engine.subscribe();
    let (ch1, _sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        // Real hardware launches the backdrop when an app dies: only the
        // idle screen running still means "nothing else running".
        ScriptedInbound::Frame(receiver_status_idle_screen_only()),
        ScriptedInbound::Hang,
    ]);
    let (ch2, sent2) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1, ch2]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        count_sent(&sent2, "LAUNCH"),
        1,
        "the backdrop does not count as another sender"
    );
    assert_eq!(count_sent(&sent2, "LOAD"), 1);
    assert_eq!(status.state("cast-1"), Some(DeviceState::Online));
    assert!(
        !saw_preempted_error(&mut events, "cast-1"),
        "the idle screen must never read as a preemption"
    );
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn app_death_close_first_relaunches_via_get_status() {
    let (engine, b) = broadcaster();
    let mut events = engine.subscribe();
    // The other ordering of the same app death: the transport CLOSE lands
    // before any RECEIVER_STATUS shows the app gone.
    let (ch1, _sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        ScriptedInbound::Frame(close_connection()),
        ScriptedInbound::Hang,
    ]);
    let (ch2, sent2) = ScriptedChannel::new(vec![
        // The reconnect asks first: GET_STATUS answers "nothing running",
        // so the actor re-establishes (re-LAUNCH + re-LOAD).
        ScriptedInbound::Frame(receiver_status_without_app()),
        ScriptedInbound::Frame(receiver_status_with("CC1AD845", "s-2", "t-2")),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1, ch2]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 2);
    // The exact reconnect sequence: CONNECT → GET_STATUS (ask first) →
    // LAUNCH (our session is gone, nothing else runs) → CONNECT to the new
    // transport → LOAD.
    assert_eq!(
        sent_types(&sent2),
        vec![
            (NS_CONNECTION.to_owned(), "CONNECT".to_owned()),
            (NS_RECEIVER.to_owned(), "GET_STATUS".to_owned()),
            (NS_RECEIVER.to_owned(), "LAUNCH".to_owned()),
            (NS_CONNECTION.to_owned(), "CONNECT".to_owned()),
            (NS_MEDIA.to_owned(), "LOAD".to_owned()),
        ]
    );
    assert_eq!(status.state("cast-1"), Some(DeviceState::Online));
    assert!(
        !saw_preempted_error(&mut events, "cast-1"),
        "an app death is never surfaced as a preemption"
    );
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn same_app_new_session_is_preemption_not_ours() {
    let (engine, b) = broadcaster();
    let mut events = engine.subscribe();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        // Another sender re-LAUNCHed the SAME Default Media Receiver: the
        // app id matches ours but the session is theirs (the
        // pychromecast/Home-Assistant ecosystem does exactly this).
        ScriptedInbound::Frame(receiver_status_with("CC1AD845", "s-2", "t-2")),
        ScriptedInbound::Hang,
    ]);
    let (ch2, sent2) = ScriptedChannel::new(vec![ScriptedInbound::Hang]);
    let connector = ScriptedConnector::new(vec![ch1, ch2]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        status.state("cast-1"),
        Some(DeviceState::Degraded),
        "a replaced session of our own app id is a preemption"
    );
    assert!(
        saw_preempted_error(&mut events, "cast-1"),
        "device.error surfaces the same-app preemption"
    );
    // Exactly the original LAUNCH/LOAD — we never re-LAUNCH over them.
    assert_eq!(count_sent(&sent1, "LAUNCH"), 1);
    assert_eq!(count_sent(&sent1, "LOAD"), 1);

    // Past the heartbeat expiry the reconnect stays hands-off.
    tokio::time::sleep(Duration::from_secs(35)).await;
    assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(count_sent(&sent2, "GET_STATUS"), 0);
    assert_eq!(count_sent(&sent2, "LAUNCH"), 0);
    assert_eq!(count_sent(&sent2, "LOAD"), 0);
    assert_eq!(status.state("cast-1"), Some(DeviceState::Degraded));
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn replaced_media_session_is_preemption() {
    let (engine, b) = broadcaster();
    let mut events = engine.subscribe();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        // Another sender JOINED our running app session and LOADed their
        // own media: no receiver-status change at all — the only signal is
        // an active media session that is not ours.
        ScriptedInbound::Frame(media_status_for(99, "PLAYING")),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1]);
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(5)).await;
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(
        snapshot.state,
        DeviceState::Degraded,
        "a foreign active media session on our app is a preemption"
    );
    assert_eq!(
        snapshot.mode.as_deref(),
        Some("preempted"),
        "the foreign PLAYING is never read as ours"
    );
    assert!(saw_preempted_error(&mut events, "cast-1"));
    // No re-LOAD over the other sender's media.
    assert_eq!(count_sent(&sent1, "LOAD"), 1);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn foreign_playing_does_not_recover_a_preempted_session() {
    let (engine, b) = broadcaster();
    let mut events = engine.subscribe();
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        // A foreign app takes the device…
        ScriptedInbound::Frame(receiver_status_with("DEADBEEF", "s-9", "t-9")),
        // …and ITS media starts playing: the stray PLAYING must not
        // un-degrade the preempted session via Recover.
        ScriptedInbound::Frame(media_status_for(99, "PLAYING")),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1]);
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(5)).await;
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(
        snapshot.state,
        DeviceState::Degraded,
        "preempted stays DEGRADED through foreign media traffic"
    );
    assert_eq!(
        snapshot.mode.as_deref(),
        Some("preempted"),
        "the foreign PLAYING never becomes our mode"
    );
    assert!(saw_preempted_error(&mut events, "cast-1"));
    assert_eq!(count_sent(&sent1, "LOAD"), 1, "still no fight");
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn reconnect_with_a_surviving_session_skips_launch_and_load() {
    let (_engine, b) = broadcaster();
    let (ch1, _sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        // A network blip drops the channel; the receiver keeps playing.
        ScriptedInbound::Drop,
    ]);
    let (ch2, sent2) = ScriptedChannel::new(vec![
        // GET_STATUS answers that OUR session (s-1) is still running: the
        // reconnect must not restart playback.
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1, ch2]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 2);
    // The whole reconnect conversation: CONNECT → GET_STATUS → CONNECT to
    // the surviving app transport. NO LAUNCH, NO LOAD — playback untouched.
    assert_eq!(
        sent_types(&sent2),
        vec![
            (NS_CONNECTION.to_owned(), "CONNECT".to_owned()),
            (NS_RECEIVER.to_owned(), "GET_STATUS".to_owned()),
            (NS_CONNECTION.to_owned(), "CONNECT".to_owned()),
        ]
    );
    let frames = sent2.lock().expect("sent log lock").clone();
    assert_eq!(
        frames[2].destination, "t-1",
        "the re-CONNECT addresses the surviving app transport"
    );
    assert_eq!(status.state("cast-1"), Some(DeviceState::Online));
    let snapshot = status.snapshot("cast-1").expect("a status row");
    assert_eq!(snapshot.mode.as_deref(), Some("playing"));
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn preemption_during_a_blip_is_not_stomped_on_reconnect() {
    let (engine, b) = broadcaster();
    let mut events = engine.subscribe();
    let (ch1, _sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Wait(Duration::from_secs(2)),
        ScriptedInbound::Drop,
    ]);
    let (ch2, sent2) = ScriptedChannel::new(vec![
        // During the blip another sender took the device (a new session of
        // the same app): GET_STATUS reveals it — re-LAUNCHing over them is
        // exactly the fight ADR-M011 forbids.
        ScriptedInbound::Frame(receiver_status_with("CC1AD845", "s-2", "t-2")),
        ScriptedInbound::Hang,
    ]);
    let connector = ScriptedConnector::new(vec![ch1, ch2]);
    let connects = connector.connect_count();
    let status = Arc::clone(b.registry());
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    let handle = actor.spawn();

    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        count_sent(&sent2, "LAUNCH"),
        0,
        "never re-LAUNCH over the sender that took the device mid-blip"
    );
    assert_eq!(count_sent(&sent2, "LOAD"), 0);
    assert_eq!(status.state("cast-1"), Some(DeviceState::Degraded));
    assert!(
        saw_preempted_error(&mut events, "cast-1"),
        "the blip-time preemption is surfaced"
    );
    drop(handle);
}

#[tokio::test]
async fn inbound_device_ping_is_answered_with_pong() {
    let (_engine, b) = broadcaster();
    let (channel, sent) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(from_device(
            NS_HEARTBEAT,
            serde_json::json!({"type": "PING"}),
        )),
    ]);
    let connector = ScriptedConnector::new(vec![channel]);
    let mut actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    );
    assert_eq!(actor.connect_step().await, PollerStep::Online);
    let _ = actor.pump_step().await;
    assert_eq!(
        count_sent(&sent, "PONG"),
        1,
        "the device's own PING is answered: {:?}",
        sent_types(&sent)
    );
}

#[tokio::test]
async fn the_load_accepted_hook_fires_at_the_first_active_media_status() {
    // DEV-D3.1: the session's started-at stamp must mark the moment the cast
    // became REAL — the receiver accepted our LOAD and created a media
    // session — never the REST accept (which would lie about failed loads)
    // and never the bare LOAD dispatch.
    let (_engine, b) = broadcaster();
    let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe = Arc::clone(&fired);
    let (channel, _sent) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
    ]);
    let connector = ScriptedConnector::new(vec![channel]);
    let mut actor = CastSessionActor::new(
        "cast-1",
        connector,
        "[2001:db8::20]:8009",
        media(),
        b,
        CastSessionConfig::default(),
    )
    .with_load_accepted_hook(Arc::new(move || {
        probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));

    // Establishment merely DISPATCHES the LOAD: not yet accepted.
    assert_eq!(actor.connect_step().await, PollerStep::Online);
    assert_eq!(
        fired.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "LOAD dispatched is not LOAD accepted — no stamp yet"
    );

    // The first MEDIA_STATUS attributing an ACTIVE media session to our LOAD
    // is the accept point (the receiver created the session; the TV shows it).
    assert_eq!(actor.pump_step().await, PollerStep::Online);
    assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Later statuses for the already-adopted session never re-fire it.
    assert_eq!(actor.pump_step().await, PollerStep::Online);
    assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_rejected_load_never_fires_the_load_accepted_hook() {
    let (_engine, b) = broadcaster();
    let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let probe = Arc::clone(&fired);
    let (channel, _sent) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(load_failed()),
    ]);
    let connector = ScriptedConnector::new(vec![channel]);
    let mut actor = CastSessionActor::new(
        "cast-1",
        connector,
        "[2001:db8::20]:8009",
        media(),
        b,
        CastSessionConfig::default(),
    )
    .with_load_accepted_hook(Arc::new(move || {
        probe.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));

    assert_eq!(actor.connect_step().await, PollerStep::Online);
    // The receiver rejected the LOAD: the session degrades and the hook must
    // never fire — a session whose TV stayed blank never "started".
    assert_eq!(actor.pump_step().await, PollerStep::Degraded);
    assert_eq!(
        fired.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a rejected LOAD must not stamp a start"
    );
}

#[tokio::test]
async fn handoff_only_joins_the_exact_app_session_and_stream_without_loading() {
    for (app, session, content, expected) in [
        ("CC1AD845", "s-1", media().url, true),
        ("CC1AD845", "s-1", "other".to_owned(), false),
        ("CC1AD845", "other", media().url, false),
        ("DEADBEEF", "s-1", media().url, false),
    ] {
        let (_, b) = broadcaster();
        let mut status = from_device(
            NS_MEDIA,
            serde_json::json!({
                "type":"MEDIA_STATUS", "requestId":2, "status":[{"mediaSessionId":17,
                "playerState":"PLAYING", "media":{"contentId":content}}]
            }),
        );
        status.source = "t-1".to_owned();
        let (channel, sent) = ScriptedChannel::new(vec![
            ScriptedInbound::Frame(receiver_status_with(app, session, "t-1")),
            ScriptedInbound::Frame(status),
        ]);
        let mut actor = CastSessionActor::new(
            "cast-1",
            ScriptedConnector::new(vec![channel]),
            "[2001:db8::20]:8009",
            media(),
            b,
            CastSessionConfig::test_fast(),
        )
        .with_handoff("s-1");
        assert_eq!(actor.connect_step().await == PollerStep::Online, expected);
        assert_eq!(count_sent(&sent, "LAUNCH"), 0);
        assert_eq!(count_sent(&sent, "LOAD"), 0);
        assert_eq!(count_sent(&sent, "STOP"), 0);
        if expected {
            assert_eq!(count_sent(&sent, "GET_STATUS"), 2);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn receiver_ladder_replacement_requires_same_transport_and_exact_content() {
    use multiview_control::devices::cast::protocol::CastAppId;
    let mut target = media();
    target.url = "https://studio.example.org/cast/test-token/master.m3u8".into();
    for (source, content, expected) in [
        ("t-1", target.url.clone(), "playing"),
        ("t-1", "other".to_owned(), "preempted"),
        ("foreign", target.url.clone(), "preempted"),
    ] {
        let (_, b) = broadcaster();
        let mut swap = from_device(
            NS_MEDIA,
            serde_json::json!({
                "type":"MEDIA_STATUS", "requestId":0, "status":[{"mediaSessionId":99,
                "playerState":"BUFFERING", "media":{"contentId":content,"contentUrl":"blob:replacement"}}]
            }),
        );
        swap.source = source.to_owned();
        let (channel, sent) = ScriptedChannel::new(vec![
            ScriptedInbound::Frame(receiver_status_with("8E05190C", "s-1", "t-1")),
            ScriptedInbound::Frame(media_status("BUFFERING", None)),
            ScriptedInbound::Frame(media_status("IDLE", Some("INTERRUPTED"))),
            ScriptedInbound::Frame(swap),
            ScriptedInbound::Frame(media_status_for(99, "PLAYING")),
            ScriptedInbound::Hang,
        ]);
        let status = Arc::clone(b.registry());
        let actor = CastSessionActor::new(
            "cast-1",
            ScriptedConnector::new(vec![channel]),
            "192.0.2.20:8009",
            target.clone(),
            b,
            CastSessionConfig {
                app_id: CastAppId::parse("8E05190C").unwrap(),
                ..CastSessionConfig::default()
            },
        );
        let handle = actor.with_receiver_ladder().spawn();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            status.snapshot("cast-1").unwrap().mode.as_deref(),
            Some(expected)
        );
        assert_eq!(count_sent(&sent, "LOAD"), 1);
        assert!(handle.try_dispatch(PollerControl::StopCast));
        tokio::task::yield_now().await;
        assert_eq!(
            count_sent(&sent, "STOP"),
            usize::from(expected == "playing")
        );
        drop(handle);
    }
}

fn reply(mut frame: CastFrame, id: u32) -> CastFrame {
    let mut body: serde_json::Value = serde_json::from_str(&frame.payload).unwrap();
    body["requestId"] = id.into();
    frame.payload = body.to_string();
    frame
}

fn confirmed_playback(url: &str) -> CastFrame {
    let mut frame = from_device(
        NS_MEDIA,
        serde_json::json!({"type":"MEDIA_STATUS","status":[{"mediaSessionId":7,"playerState":"PLAYING","media":{"contentId":url}}]}),
    );
    frame.source = "t-1".into();
    frame
}

type Seen = Arc<std::sync::Mutex<Vec<(u32, u64, String)>>>;

fn maint_hook() -> (
    multiview_control::devices::cast::session::MaintenanceHook,
    Seen,
) {
    let seen: Seen = Arc::default();
    let sink = Arc::clone(&seen);
    (
        Arc::new(move |n, d, r| sink.lock().expect("lock").push((n, d, r.to_owned()))),
        seen,
    )
}

fn maintained(
    channels: Vec<ScriptedChannel>,
    hook: multiview_control::devices::cast::session::MaintenanceHook,
    b: DeviceBroadcaster,
) -> (
    multiview_control::devices::PollerHandle,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let connector = ScriptedConnector::new(channels);
    let connects = connector.connect_count();
    let actor = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    )
    .with_maintenance(hook);
    (actor.spawn(), connects)
}

#[tokio::test(start_paused = true)]
async fn maintained_network_loss_backs_off_5_10_20_40_60_60_and_resets() {
    let (_engine, b) = broadcaster();
    let (hook, seen) = maint_hook();
    // No channels at all: every connect is refused.
    let (handle, connects) = maintained(vec![], hook, b);
    tokio::time::sleep(Duration::from_secs(190)).await;
    let delays: Vec<u64> = seen.lock().unwrap().iter().map(|e| e.1).collect();
    assert_eq!(delays, vec![5, 10, 20, 40, 60, 60]);
    let first = seen.lock().unwrap()[0].clone();
    assert_eq!((first.0, first.2.as_str()), (1, "network"));
    assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 6);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn maintained_first_start_asks_status_first_and_never_launches_over_any_app() {
    let (_engine, b) = broadcaster();
    let (hook, seen) = maint_hook();
    // Same app id, different session: still busy.
    let (ch1, sent1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_with_app(), 1)),
        ScriptedInbound::Hang,
    ]);
    let (ch2, sent2) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_with("YouTube", "x", "tx"), 2)),
        ScriptedInbound::Hang,
    ]);
    let (ch3, sent3) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_idle_screen_only(), 3)),
        ScriptedInbound::Frame(reply(receiver_status_with_app(), 4)),
        ScriptedInbound::Frame(confirmed_playback(&media().url)),
        ScriptedInbound::Hang,
    ]);
    let (handle, connects) = maintained(vec![ch1, ch2, ch3], hook, b);
    tokio::time::sleep(Duration::from_secs(5 + 10 + 1)).await;
    assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 3);
    for sent in [&sent1, &sent2] {
        assert_eq!(count_sent(sent, "GET_STATUS"), 1);
        assert_eq!(count_sent(sent, "LAUNCH"), 0, "never launch over an app");
        assert_eq!(count_sent(sent, "STOP"), 0, "never stop a foreign app");
    }
    assert_eq!(count_sent(&sent3, "LAUNCH"), 1);
    assert_eq!(count_sent(&sent3, "LOAD"), 1);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![(1, 5, "busy".to_owned()), (2, 10, "busy".to_owned())]
    );
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn maintained_receiver_stop_retries_and_healthy_playback_resets_backoff() {
    let (_engine, b) = broadcaster();
    let (hook, seen) = maint_hook();
    let (ch1, _s1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_without_app(), 1)),
        ScriptedInbound::Frame(reply(receiver_status_with_app(), 2)),
        ScriptedInbound::Frame(confirmed_playback(&media().url)),
        ScriptedInbound::Wait(Duration::from_secs(1)),
        // Local receiver stop.
        ScriptedInbound::Frame(reply(receiver_status_without_app(), 0)),
        ScriptedInbound::Hang,
    ]);
    let (ch2, _s2) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_without_app(), 4)),
        ScriptedInbound::Frame(reply(receiver_status_with_app(), 5)),
        ScriptedInbound::Frame(confirmed_playback(&media().url)),
        ScriptedInbound::Wait(Duration::from_secs(1)),
        ScriptedInbound::Drop,
    ]);
    let (handle, _c) = maintained(vec![ch1, ch2], hook, b);
    tokio::time::sleep(Duration::from_secs(30)).await;
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0], (1, 5, "receiver".to_owned()));
    // Playing in between reset the counter: the next failure is #1 again.
    assert_eq!(seen[1], (1, 5, "network".to_owned()));
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn maintained_preemption_retries_busy_and_stop_stays_responsive() {
    let (_engine, b) = broadcaster();
    let (hook, seen) = maint_hook();
    let (ch1, _s1) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_without_app(), 1)),
        ScriptedInbound::Frame(reply(receiver_status_with_app(), 2)),
        ScriptedInbound::Frame(confirmed_playback(&media().url)),
        ScriptedInbound::Wait(Duration::from_secs(1)),
        ScriptedInbound::Frame(reply(receiver_status_with("CC1AD845", "other", "t-2"), 0)),
        ScriptedInbound::Hang,
    ]);
    let (ch2, s2) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_with("CC1AD845", "other", "t-2"), 4)),
        ScriptedInbound::Hang,
    ]);
    let (handle, _c) = maintained(vec![ch1, ch2], hook, b);
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(seen.lock().unwrap()[0], (1, 5, "busy".to_owned()));
    assert_eq!(count_sent(&s2, "LAUNCH"), 0);
    // STOP while waiting in the busy backoff exits promptly.
    assert!(handle.try_dispatch(PollerControl::StopCast));
    let task = handle.into_join_handle();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("STOP is answered promptly during the busy backoff")
        .expect("clean exit");
    assert_eq!(count_sent(&s2, "STOP"), 0, "no foreign STOP");
}

#[tokio::test(start_paused = true)]
async fn maintained_does_not_adopt_racing_foreign_first_status() {
    let (_engine, b) = broadcaster();
    let (hook, seen) = maint_hook();
    let (channel, sent) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_without_app(), 1)),
        ScriptedInbound::Frame(reply(receiver_status_with_app(), 2)),
        ScriptedInbound::Frame(confirmed_playback("https://unrelated.invalid/show")),
        ScriptedInbound::Hang,
    ]);
    let (handle, _) = maintained(vec![channel], hook, b);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(seen.lock().unwrap()[0].2, "busy");
    assert!(handle.try_dispatch(PollerControl::StopCast));
    handle.into_join_handle().await.unwrap();
    assert_eq!(count_sent(&sent, "STOP"), 0);
}

#[tokio::test(start_paused = true)]
async fn maintained_ignores_unsolicited_same_app_during_launch() {
    let (_engine, b) = broadcaster();
    let (hook, _) = maint_hook();
    let (channel, sent) = ScriptedChannel::new(vec![
        ScriptedInbound::Frame(reply(receiver_status_without_app(), 1)),
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Hang,
    ]);
    let (handle, _) = maintained(vec![channel], hook, b);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(count_sent(&sent, "LAUNCH"), 1);
    assert_eq!(count_sent(&sent, "LOAD"), 0);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn restart_reloads_only_the_prior_accepted_url_and_never_a_foreign_show() {
    use sha2::{Digest, Sha256};
    let prior = "https://previous.invalid/cast/expired/master.m3u8";
    for (url, expected) in [(prior, 1), ("https://another.invalid/different", 0)] {
        let (_engine, b) = broadcaster();
        let (hook, _) = maint_hook();
        let (channel, sent) = ScriptedChannel::new(vec![
            ScriptedInbound::Frame(reply(receiver_status_with_app(), 1)),
            ScriptedInbound::Frame(reply(confirmed_playback(url), 2)),
            ScriptedInbound::Hang,
        ]);
        let actor = CastSessionActor::new(
            "cast-1",
            ScriptedConnector::new(vec![channel]),
            "192.0.2.20:8009",
            media(),
            b,
            CastSessionConfig::default(),
        )
        .with_maintenance(hook)
        .with_prior_media(Some(Sha256::digest(prior.as_bytes()).into()));
        let handle = actor.spawn();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(count_sent(&sent, "LAUNCH"), 0);
        assert_eq!(count_sent(&sent, "LOAD"), expected);
        assert!(handle.try_dispatch(PollerControl::StopCast));
        handle.into_join_handle().await.unwrap();
        assert_eq!(count_sent(&sent, "STOP"), 0);
    }
}

/// Hands out scripted channels only at `open` addresses and logs every dial.
struct Network {
    open: Vec<&'static str>,
    dials: Arc<std::sync::Mutex<Vec<String>>>,
    scripts: std::sync::Mutex<std::collections::VecDeque<Vec<ScriptedInbound>>>,
}

impl multiview_control::devices::cast::session::CastConnector for Network {
    type Channel = ScriptedChannel;

    fn connect(
        &self,
        authority: &str,
    ) -> impl std::future::Future<
        Output = Result<
            ScriptedChannel,
            multiview_control::devices::cast::session::CastChannelError,
        >,
    > + Send {
        self.dials.lock().unwrap().push(authority.to_owned());
        let script = if self.open.contains(&authority) {
            self.scripts.lock().unwrap().pop_front()
        } else {
            None
        };
        std::future::ready(
            script
                .map(|script| ScriptedChannel::new(script).0)
                .ok_or_else(|| {
                    multiview_control::devices::cast::session::CastChannelError::new("refused")
                }),
        )
    }
}

type Answers = Vec<Option<(&'static str, Option<&'static str>)>>;

/// An actor bound to a receiver: `first` where it started, `answers` what each
/// later resolution finds (then nothing). Returns the dials, the resolution
/// count and the connected addresses.
#[allow(clippy::type_complexity)]
fn bound(
    first: (&str, Option<&str>),
    answers: Answers,
    open: Vec<&'static str>,
    scripts: Vec<Vec<ScriptedInbound>>,
) -> (
    CastSessionActor<Network>,
    Arc<std::sync::Mutex<Vec<String>>>,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::Mutex<Vec<String>>>,
) {
    use multiview_control::devices::cast::session::{ReceiverBinding, ReceiverEndpoint};
    let endpoint = |(address, fallback): (&str, Option<&str>)| ReceiverEndpoint {
        address: address.to_owned(),
        fallback: fallback.map(str::to_owned),
    };
    let (_engine, b) = broadcaster();
    let dials = Arc::new(std::sync::Mutex::new(Vec::new()));
    let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let connected = Arc::new(std::sync::Mutex::new(Vec::new()));
    let answers: Vec<_> = answers.into_iter().map(|a| a.map(endpoint)).collect();
    let (count, sink) = (Arc::clone(&lookups), Arc::clone(&connected));
    let actor = CastSessionActor::new(
        "cast-1",
        Network {
            open,
            dials: Arc::clone(&dials),
            scripts: std::sync::Mutex::new(scripts.into()),
        },
        first.0,
        media(),
        b,
        CastSessionConfig::default(),
    )
    .with_receiver(
        ReceiverBinding {
            endpoint: endpoint(first),
            resolver: Arc::new(move || {
                let n = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let answer = answers.get(n).cloned().flatten();
                Box::pin(async move { answer })
            }),
        },
        Arc::new(move |address| sink.lock().unwrap().push(address.to_owned())),
    );
    (actor, dials, lookups, connected)
}

fn playing_then(end: ScriptedInbound) -> Vec<ScriptedInbound> {
    vec![
        ScriptedInbound::Frame(receiver_status_with_app()),
        ScriptedInbound::Frame(media_status("PLAYING", None)),
        end,
    ]
}

#[tokio::test(start_paused = true)]
async fn a_bound_session_follows_its_receiver_and_never_redials_the_old_address() {
    let (old, new) = ("[2001:db8::1]:8009", "[2001:db8::2]:8009");
    // The old address still answers: it belongs to another display now.
    let (actor, dials, lookups, connected) = bound(
        (old, None),
        vec![Some((new, None))],
        vec![old, new],
        vec![
            playing_then(ScriptedInbound::Drop),
            playing_then(ScriptedInbound::Hang),
        ],
    );
    let handle = actor.spawn();
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(*dials.lock().unwrap(), [old, new]);
    assert_eq!(*connected.lock().unwrap(), [old, new]);
    assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn a_missing_receiver_is_searched_on_a_growing_pause_without_any_dial() {
    let old = "[2001:db8::1]:8009";
    let (actor, dials, lookups, _) = bound(
        (old, None),
        vec![],
        vec![old],
        vec![playing_then(ScriptedInbound::Drop)],
    );
    let handle = actor.spawn();
    // Lost at 0 s; searched at 5, 15, 35, 75 and 135 s.
    tokio::time::sleep(Duration::from_secs(145)).await;
    assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 5);
    assert_eq!(*dials.lock().unwrap(), [old]);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn ipv4_is_tried_only_after_ipv6_refuses() {
    let (v6, v4) = ("[2001:db8::1]:8009", "192.0.2.1:8009");
    let (mut actor, dials, _, connected) = bound(
        (v6, Some(v4)),
        vec![],
        vec![v4],
        vec![playing_then(ScriptedInbound::Hang)],
    );
    assert_eq!(actor.connect_step().await, PollerStep::Online);
    assert_eq!(*dials.lock().unwrap(), [v6, v4]);
    assert_eq!(*connected.lock().unwrap(), [v4]);

    let (mut actor, dials, _, _) = bound(
        (v6, Some(v4)),
        vec![],
        vec![v6, v4],
        vec![playing_then(ScriptedInbound::Hang)],
    );
    assert_eq!(actor.connect_step().await, PollerStep::Online);
    assert_eq!(*dials.lock().unwrap(), [v6]);
}

#[tokio::test(start_paused = true)]
async fn a_receiver_that_refuses_to_launch_is_searched_less_and_less() {
    let old = "[2001:db8::1]:8009";
    let refused = from_device(
        NS_RECEIVER,
        serde_json::json!({ "type": "LAUNCH_ERROR", "requestId": 1, "reason": "NOT_ALLOWED" }),
    );
    let (actor, dials, _, _) = bound(
        (old, None),
        vec![Some((old, None)); 8],
        vec![old],
        vec![vec![ScriptedInbound::Frame(refused), ScriptedInbound::Hang]; 8],
    );
    let handle = actor.spawn();
    // Attempts at 0, 5, 15, 35, 75 and 135 s: a connect is not a success.
    tokio::time::sleep(Duration::from_secs(140)).await;
    assert_eq!(dials.lock().unwrap().len(), 6);
    drop(handle);
}

/// A session on the Conspect receiver, driven by `script` after the launch.
fn page_session(
    script: Vec<ScriptedInbound>,
) -> (
    multiview_control::devices::PollerHandle,
    SentFrames,
    Arc<DeviceStatusRegistry>,
) {
    let (handle, sent, status) = page_sessions(vec![script], None);
    (handle, sent.into_iter().next().unwrap(), status)
}

/// The same over one channel per script, optionally maintained.
fn page_sessions(
    scripts: Vec<Vec<ScriptedInbound>>,
    hook: Option<multiview_control::devices::cast::session::MaintenanceHook>,
) -> (
    multiview_control::devices::PollerHandle,
    Vec<SentFrames>,
    Arc<DeviceStatusRegistry>,
) {
    use multiview_control::devices::cast::protocol::CastAppId;
    let (channels, sent): (Vec<_>, Vec<_>) = scripts
        .into_iter()
        .map(|script| {
            let mut frames = Vec::new();
            if hook.is_some() {
                // The answer to the maintained question before a LAUNCH.
                frames.push(ScriptedInbound::Frame(reply(
                    receiver_status_without_app(),
                    1,
                )));
            }
            let running = receiver_status_with("8E05190C", "s-1", "t-1");
            let request = if hook.is_some() { 2 } else { 0 };
            frames.push(ScriptedInbound::Frame(reply(running, request)));
            frames.extend(script);
            ScriptedChannel::new(frames)
        })
        .unzip();
    let (_engine, b) = broadcaster();
    let status = Arc::clone(b.registry());
    let mut actor = CastSessionActor::new(
        "cast-1",
        ScriptedConnector::new(channels),
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig {
            app_id: CastAppId::parse("8E05190C").unwrap(),
            // Scripted waits must not be cut short by the heartbeat.
            ping_interval: Duration::from_secs(500),
            pong_timeout: Duration::from_secs(900),
            ..CastSessionConfig::default()
        },
    )
    .with_receiver_ladder();
    if let Some(hook) = hook {
        actor = actor.with_maintenance(hook);
    }
    (actor.spawn(), sent, status)
}

/// A page MEDIA_STATUS with `rows` of `(id, state, idle reason, content)`.
fn page_status(request: u32, rows: &[(i64, &str, Option<&str>, Option<&str>)]) -> ScriptedInbound {
    let rows: Vec<_> = rows
        .iter()
        .map(|(id, state, reason, content)| {
            let mut row = serde_json::json!({ "mediaSessionId": id, "playerState": state });
            if let Some(reason) = reason {
                row["idleReason"] = (*reason).into();
            }
            if let Some(content) = content {
                row["media"] = serde_json::json!({ "contentId": content });
            }
            row
        })
        .collect();
    let mut frame = from_device(
        NS_MEDIA,
        serde_json::json!({ "type": "MEDIA_STATUS", "requestId": request, "status": rows }),
    );
    frame.source = "t-1".into();
    ScriptedInbound::Frame(frame)
}

fn mode(status: &DeviceStatusRegistry) -> String {
    status.snapshot("cast-1").unwrap().mode.unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_slow_receiver_start_and_its_own_swaps_are_never_interrupted() {
    let url = media().url;
    let cancelled = from_device(
        NS_MEDIA,
        serde_json::json!({ "type": "LOAD_CANCELLED", "requestId": 2 }),
    );
    let (handle, sent, status) = page_session(vec![
        page_status(0, &[]),
        ScriptedInbound::Wait(Duration::from_secs(4)),
        page_status(0, &[(1, "IDLE", None, None)]),
        ScriptedInbound::Wait(Duration::from_secs(5)),
        ScriptedInbound::Frame(cancelled),
        page_status(0, &[(1, "BUFFERING", None, None)]),
        ScriptedInbound::Wait(Duration::from_secs(1)),
        page_status(0, &[(1, "IDLE", Some("INTERRUPTED"), None)]),
        ScriptedInbound::Wait(Duration::from_secs(8)),
        // The new session arrives behind the ended row of the old one.
        page_status(
            0,
            &[
                (1, "IDLE", Some("INTERRUPTED"), None),
                (2, "PLAYING", None, Some(&url)),
            ],
        ),
        ScriptedInbound::Hang,
    ]);
    for (seconds, expected) in [
        (3, "loading"),
        (5, "loading"),
        (4, "loading"),
        (8, "playing"),
    ] {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        assert_eq!(mode(&status), expected);
    }
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(mode(&status), "playing");
    assert_eq!(count_sent(&sent, "LOAD"), 1);
    assert!(handle.try_dispatch(PollerControl::StopCast));
    tokio::task::yield_now().await;
    assert_eq!(count_sent(&sent, "STOP"), 1, "the display is cleared");
}

#[tokio::test(start_paused = true)]
async fn a_receiver_that_never_starts_is_loaded_again_within_the_budget() {
    let (handle, sent, status) = page_session(vec![
        page_status(0, &[]),
        ScriptedInbound::Wait(Duration::from_secs(20)),
        // A repeated empty status does not extend the wait.
        page_status(0, &[]),
        ScriptedInbound::Hang,
    ]);
    tokio::time::sleep(Duration::from_secs(29)).await;
    assert_eq!(mode(&status), "loading");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(mode(&status), "no-media");
    assert_eq!(count_sent(&sent, "LOAD"), 1);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(count_sent(&sent, "LOAD"), 2);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn unidentified_media_is_asked_for_once_and_foreign_media_is_left_alone() {
    let url = media().url;
    // LAUNCH is request 1, LOAD 2, the question 3.
    for (answer, expected) in [
        (Some(url.as_str()), "playing"),
        (Some("https://other.example/x"), "preempted"),
        (None, "preempted"),
    ] {
        let (handle, sent, status) = page_session(vec![
            page_status(0, &[(1, "PLAYING", None, None)]),
            page_status(0, &[(2, "BUFFERING", None, None)]),
            page_status(0, &[(2, "BUFFERING", None, None)]),
            page_status(3, &[(2, "PLAYING", None, answer)]),
            ScriptedInbound::Hang,
        ]);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(mode(&status), expected);
        assert_eq!(count_sent(&sent, "GET_STATUS"), 1);
        assert_eq!(count_sent(&sent, "LOAD"), 1);
        drop(handle);
    }
    // Another sender's media beside our ended row: never loaded over.
    let (handle, sent, status) = page_session(vec![
        page_status(0, &[(1, "PLAYING", None, Some(&url))]),
        page_status(
            0,
            &[
                (1, "IDLE", Some("INTERRUPTED"), None),
                (2, "PLAYING", None, Some("https://other.example/x")),
            ],
        ),
        ScriptedInbound::Hang,
    ]);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(mode(&status), "preempted");
    assert_eq!(count_sent(&sent, "LOAD"), 1);
    assert!(handle.try_dispatch(PollerControl::StopCast));
    tokio::task::yield_now().await;
    assert_eq!(count_sent(&sent, "STOP"), 0);
}

#[tokio::test(start_paused = true)]
async fn a_maintained_session_follows_the_page_between_transports() {
    let url = media().url;
    let playing = |id| (id, "PLAYING", None, Some(url.as_str()));
    let ended = (1, "IDLE", Some("INTERRUPTED"), None);
    for swap in [vec![playing(2)], vec![ended, playing(2)]] {
        let (hook, seen) = maint_hook();
        let (handle, sent, status) = page_sessions(
            vec![vec![
                page_status(0, &[playing(1)]),
                ScriptedInbound::Wait(Duration::from_secs(1)),
                page_status(0, &swap),
                page_status(0, &[playing(2)]),
                // An update may omit the media of a session that is ours.
                page_status(0, &[(2, "PLAYING", None, None)]),
                ScriptedInbound::Hang,
            ]],
            Some(hook),
        );
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(mode(&status), "playing");
        assert_eq!(seen.lock().unwrap().len(), 0);
        assert_eq!(count_sent(&sent[0], "LOAD"), 1);
        assert!(handle.try_dispatch(PollerControl::StopCast));
        tokio::task::yield_now().await;
        assert_eq!(count_sent(&sent[0], "STOP"), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_channel_lost_during_a_start_keeps_a_deadline_and_asks_what_plays() {
    let url = media().url;
    let lost = || vec![page_status(0, &[]), ScriptedInbound::Drop];
    let (handle, sent, status) = page_sessions(
        vec![
            lost(),
            vec![
                page_status(0, &[(1, "PLAYING", None, Some(&url))]),
                ScriptedInbound::Hang,
            ],
        ],
        None,
    );
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(mode(&status), "playing");
    assert_eq!(count_sent(&sent[1], "GET_STATUS"), 2);
    assert_eq!(count_sent(&sent[1], "LOAD"), 0);
    drop(handle);

    // No answer: reconnected at 5 s, given up at 35 s, loaded again at 40 s.
    let (handle, sent, status) = page_sessions(vec![lost(), vec![ScriptedInbound::Hang]], None);
    tokio::time::sleep(Duration::from_secs(34)).await;
    assert_eq!(mode(&status), "loading");
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(count_sent(&sent[1], "LOAD"), 1);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_question_does_not_outlive_the_media() {
    let url = media().url;
    let (handle, sent, status) = page_session(vec![
        page_status(0, &[(1, "PLAYING", None, Some(&url))]),
        page_status(0, &[(2, "BUFFERING", None, None)]),
        page_status(0, &[]),
        ScriptedInbound::Hang,
    ]);
    // The start time ends at 30 s: lost media, not another sender.
    tokio::time::sleep(Duration::from_secs(32)).await;
    assert_eq!(mode(&status), "no-media");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(count_sent(&sent, "LOAD"), 2);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn stopping_a_preempted_session_closes_only_an_app_that_shows_nothing_foreign() {
    let url = media().url;
    let foreign = (9, "PLAYING", None, Some("https://other.example/x"));
    let own = (1, "PLAYING", None, Some(url.as_str()));
    let ended = (9, "IDLE", Some("CANCELLED"), None);
    let retrying = (9, "IDLE", Some("ERROR"), None);
    let finished = (9, "IDLE", Some("FINISHED"), None);
    let unknown = (9, "PLAYING", None, None);
    let starting = (9, "IDLE", None, None);
    let swapping = (9, "IDLE", Some("INTERRUPTED"), None);
    let newer = (9, "SOMETHING_NEW", None, None);
    let same_app = || receiver_status_with("8E05190C", "s-1", "t-1");
    let instant = Duration::ZERO;
    // LAUNCH is request 1, LOAD 2, the two questions of the stop 3 and 4.
    for (delay, running, shows, stops) in [
        (instant, same_app(), vec![], 0),
        (instant, same_app(), vec![starting], 0),
        (instant, same_app(), vec![swapping], 0),
        (instant, same_app(), vec![retrying], 0),
        (instant, same_app(), vec![finished], 0),
        (instant, same_app(), vec![ended, newer], 0),
        (instant, same_app(), vec![ended], 1),
        (instant, same_app(), vec![own], 1),
        (instant, same_app(), vec![foreign], 0),
        (instant, same_app(), vec![unknown], 0),
        (instant, same_app(), vec![own, foreign], 0),
        (Duration::from_secs(5), same_app(), vec![ended], 0),
        (
            instant,
            receiver_status_with("8E05190C", "s-2", "t-2"),
            vec![ended],
            0,
        ),
        (instant, receiver_status_without_app(), vec![ended], 0),
    ] {
        let (handle, sent, status) = page_session(vec![
            page_status(0, &[own]),
            page_status(0, &[foreign]),
            // The stop cancels this receive; the answers follow it.
            ScriptedInbound::Wait(Duration::from_secs(400)),
            ScriptedInbound::Wait(delay),
            ScriptedInbound::Frame(reply(running, 3)),
            page_status(4, &shows),
            ScriptedInbound::Hang,
        ]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(mode(&status), "preempted");
        assert!(handle.try_dispatch(PollerControl::StopCast));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            count_sent(&sent, "STOP"),
            stops,
            "{shows:?} after {delay:?}"
        );
        drop(handle);
    }
}

#[tokio::test(start_paused = true)]
async fn a_preempted_session_can_still_be_released_after_a_reconnect() {
    let url = media().url;
    let (handle, sent, status) = page_sessions(
        vec![
            vec![
                page_status(0, &[(1, "PLAYING", None, Some(&url))]),
                page_status(0, &[(9, "PLAYING", None, Some("https://other.example/x"))]),
                ScriptedInbound::Drop,
            ],
            vec![
                ScriptedInbound::Wait(Duration::from_secs(400)),
                ScriptedInbound::Frame(reply(receiver_status_with("8E05190C", "s-1", "t-1"), 3)),
                page_status(4, &[(9, "IDLE", Some("CANCELLED"), None)]),
                ScriptedInbound::Hang,
            ],
        ],
        None,
    );
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(mode(&status), "preempted");
    assert!(handle.try_dispatch(PollerControl::StopCast));
    tokio::time::sleep(Duration::from_secs(2)).await;
    // The new channel has to join the app before it can ask it anything.
    let connects: Vec<_> = sent[1]
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f.namespace == NS_CONNECTION && f.payload.contains("CONNECT"))
        .map(|f| f.destination.clone())
        .collect();
    assert_eq!(connects, [PLATFORM_RECEIVER_ID, "t-1"]);
    assert_eq!(count_sent(&sent[1], "STOP"), 1);
}

/// An ad-hoc session by address over `scripts`; later connects are refused.
fn one_shot(
    scripts: Vec<Vec<ScriptedInbound>>,
) -> (
    multiview_control::devices::PollerHandle,
    Vec<SentFrames>,
    Arc<DeviceStatusRegistry>,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    use multiview_control::devices::cast::protocol::CastAppId;
    let (channels, sent): (Vec<_>, Vec<_>) = scripts.into_iter().map(ScriptedChannel::new).unzip();
    let connector = ScriptedConnector::new(channels);
    let connects = connector.connect_count();
    let (_engine, b) = broadcaster();
    let status = Arc::clone(b.registry());
    let ended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&ended);
    let handle = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig {
            app_id: CastAppId::parse("8E05190C").unwrap(),
            // A ping cancels a scripted wait: keep it out of the first 50 s.
            ping_interval: Duration::from_secs(50),
            pong_timeout: Duration::from_secs(150),
            ..CastSessionConfig::default()
        },
    )
    .with_receiver_ladder()
    .with_one_shot(Arc::new(move || {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }))
    .spawn();
    (handle, sent, status, connects, ended)
}

fn seen(count: &std::sync::atomic::AtomicUsize) -> usize {
    count.load(std::sync::atomic::Ordering::SeqCst)
}

fn page_runs() -> ScriptedInbound {
    ScriptedInbound::Frame(receiver_status_with("8E05190C", "s-1", "t-1"))
}

#[tokio::test(start_paused = true)]
async fn a_one_shot_session_redials_less_and_less_and_then_gives_up() {
    let (handle, _, status, connects, ended) = one_shot(vec![]);
    // Dials at 0, 5, 15 and 35 s; the next would be at 75 s, after the end.
    for (seconds, dials) in [(4, 1), (2, 2), (8, 2), (2, 3), (18, 3), (2, 4), (23, 4)] {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        assert_eq!(seen(&connects), dials);
        assert_eq!(seen(&ended), 0);
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(seen(&ended), 1);
    assert_eq!(mode(&status), "unreachable");
    let snapshot = status.snapshot("cast-1").unwrap();
    assert_eq!(snapshot.state, DeviceState::Unreachable);
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!((seen(&connects), seen(&ended)), (4, 1));
    assert!(handle.try_dispatch(PollerControl::StopCast));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        seen(&connects),
        4,
        "a stop does not dial a display it never had"
    );
}

#[tokio::test(start_paused = true)]
async fn a_channel_that_opens_and_closes_does_not_reset_the_budget() {
    let (handle, _, _, connects, ended) = one_shot(vec![vec![ScriptedInbound::Drop]; 50]);
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert_eq!((seen(&connects), seen(&ended)), (4, 1));
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn a_session_that_played_gets_more_time_and_recovers() {
    let url = media().url;
    let playing = || page_status(0, &[(1, "PLAYING", None, Some(&url))]);
    let (handle, _, status, connects, ended) = one_shot(vec![
        vec![page_runs(), playing(), ScriptedInbound::Drop],
        vec![ScriptedInbound::Drop],
        vec![page_runs(), playing(), ScriptedInbound::Drop],
    ]);
    // Lost at 0 s, again at 5 s, back and lost at 15 s: playback restores the
    // whole time, so the end is at 615 s and not at 600 s.
    tokio::time::sleep(Duration::from_secs(610)).await;
    assert_eq!(seen(&ended), 0);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(seen(&ended), 1);
    assert_eq!(mode(&status), "unreachable");
    // 3 channels, then 20, 30, 50, 90 s and every 60 s from 150 to 570 s.
    assert_eq!(seen(&connects), 15);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn the_last_failed_load_stops_our_app_and_closes_the_socket() {
    let mut script = vec![page_runs()];
    for _ in 0..4 {
        script.push(ScriptedInbound::Frame(load_failed()));
        script.push(ScriptedInbound::Wait(Duration::from_secs(100)));
    }
    let (handle, sent, status, connects, ended) = one_shot(vec![script]);
    tokio::time::sleep(Duration::from_secs(40)).await;
    assert_eq!(count_sent(&sent[0], "LOAD"), 4);
    assert_eq!(count_sent(&sent[0], "STOP"), 1);
    assert_eq!(seen(&ended), 1);
    assert_eq!(mode(&status), "load-failed");
    let pings = count_sent(&sent[0], "PING");
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert_eq!(count_sent(&sent[0], "PING"), pings, "the socket is closed");
    assert_eq!(mode(&status), "load-failed", "the reason stays");
    assert!(handle.try_dispatch(PollerControl::StopCast));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!((seen(&connects), count_sent(&sent[0], "STOP")), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_preempted_one_shot_leaves_the_display_and_a_stop_checks_it_once() {
    let url = media().url;
    let foreign = (9, "PLAYING", None, Some("https://other.example/x"));
    for (shows, stops) in [(foreign, 0), ((9, "IDLE", Some("CANCELLED"), None), 1)] {
        let (handle, sent, status, connects, ended) = one_shot(vec![
            vec![
                page_runs(),
                page_status(0, &[(1, "PLAYING", None, Some(&url))]),
                page_status(0, &[foreign]),
                ScriptedInbound::Hang,
            ],
            vec![
                ScriptedInbound::Frame(reply(receiver_status_with("8E05190C", "s-1", "t-1"), 4)),
                page_status(5, &[shows]),
                ScriptedInbound::Hang,
            ],
        ]);
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!((seen(&connects), seen(&ended)), (1, 1));
        assert_eq!(count_sent(&sent[0], "PING"), 0, "the socket is closed");
        assert_eq!(count_sent(&sent[0], "STOP"), 0);
        assert_eq!(mode(&status), "preempted");
        assert!(handle.try_dispatch(PollerControl::StopCast));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(seen(&connects), 2);
        assert_eq!(count_sent(&sent[1], "STOP"), stops);
    }
}

#[tokio::test(start_paused = true)]
async fn a_maintained_session_never_ends_by_itself() {
    let (hook, retries) = maint_hook();
    let (_engine, b) = broadcaster();
    let ended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let connector = ScriptedConnector::new(vec![]);
    let connects = connector.connect_count();
    let handle = CastSessionActor::new(
        "cast-1",
        connector,
        "192.0.2.20:8009",
        media(),
        b,
        CastSessionConfig::default(),
    )
    .with_maintenance(hook)
    .with_one_shot(Arc::new({
        let ended = Arc::clone(&ended);
        move || {
            ended.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }))
    .spawn();
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(seen(&ended), 0);
    assert!(seen(&connects) > 55);
    assert_eq!(retries.lock().unwrap().last().unwrap().1, 60);
    drop(handle);
}

#[tokio::test(start_paused = true)]
async fn on_the_default_receiver_a_cancelled_last_load_is_not_followed_by_a_stop() {
    let cancelled = || {
        ScriptedInbound::Frame(from_device(
            NS_MEDIA,
            serde_json::json!({ "type": "LOAD_CANCELLED", "requestId": 2 }),
        ))
    };
    for (last, stops) in [(cancelled(), 0), (ScriptedInbound::Frame(load_failed()), 1)] {
        let mut script = vec![ScriptedInbound::Frame(receiver_status_with_app())];
        for _ in 0..3 {
            script.push(ScriptedInbound::Frame(load_failed()));
            script.push(ScriptedInbound::Wait(Duration::from_secs(100)));
        }
        script.extend([last, ScriptedInbound::Hang]);
        let (channel, sent) = ScriptedChannel::new(script);
        let (_engine, b) = broadcaster();
        let ended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&ended);
        let handle = CastSessionActor::new(
            "cast-1",
            ScriptedConnector::new(vec![channel]),
            "192.0.2.20:8009",
            media(),
            b,
            CastSessionConfig {
                ping_interval: Duration::from_secs(50),
                pong_timeout: Duration::from_secs(150),
                ..CastSessionConfig::default()
            },
        )
        .with_one_shot(Arc::new(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }))
        .spawn();
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert_eq!(
            count_sent(&sent, "LOAD"),
            4,
            "the budget holds without a stream"
        );
        assert_eq!((seen(&ended), count_sent(&sent, "STOP")), (1, stops));
        drop(handle);
    }
}
