#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
//! Recorder health-warning emit seam through the engine publisher (REC-11).
//!
//! This is the join between the two halves of the feature that cannot live in
//! one crate: `multiview-output` owns the recorders, so it must not depend on
//! `multiview-engine` (which already depends on it). The seam therefore *returns*
//! the events to publish, and the caller — the engine-side recorder plumbing —
//! iterates them into the existing drop-oldest [`EnginePublisher`], exactly as
//! `RistSenderLink::pump_stats` does for the stats bridge.
//!
//! These tests prove that contract end-to-end (seam → publisher → subscriber) and
//! re-assert invariants #1 and #10 on the new data-plane seam: publishing
//! recording warnings is synchronous, bounded-time, and a subscriber that never
//! reads observes drop-oldest (`Lagged`), never back-pressure.

use std::time::{Duration, Instant};

use multiview_engine::{EnginePublisher, TryRecvError};
use multiview_events::{Event, WarningCode};
use multiview_output::recording_warning::RecordingWarningSeam;

/// Publish every event the seam produced, mirroring the recorder call site.
fn publish(publisher: &EnginePublisher<u64, Event>, events: Vec<Event>) {
    for event in events {
        publisher.publish_event(event);
    }
}

#[test]
fn raised_recording_warning_reaches_a_subscriber_through_the_publisher() {
    let publisher: EnginePublisher<u64, Event> = EnginePublisher::new(16);
    let mut sub = publisher.subscribe();
    let mut seam = RecordingWarningSeam::new();

    publish(
        &publisher,
        seam.raise(WarningCode::IsoDiskPressure, "iso:cam1 free 1.0 GiB", 42),
    );

    let seq_event = sub.try_recv().unwrap();
    match seq_event.event.as_ref() {
        Event::HealthWarningRaised(w) => {
            assert_eq!(w.code, WarningCode::IsoDiskPressure);
            assert_eq!(w.subsystem, "recording");
            assert!(w.active);
            assert_ne!(w.remediation, "");
            assert_eq!(w.since, 42);
        }
        other => panic!("expected HealthWarningRaised, got {other:?}"),
    }
    // Nothing else was published: the raise is a single coalesced edge.
    assert!(matches!(sub.try_recv(), Err(TryRecvError::Empty)));
}

#[test]
fn cleared_recording_warning_reaches_a_subscriber_through_the_publisher() {
    let publisher: EnginePublisher<u64, Event> = EnginePublisher::new(16);
    let mut sub = publisher.subscribe();
    let mut seam = RecordingWarningSeam::new();

    publish(
        &publisher,
        seam.raise(WarningCode::ProgramDiskPressure, "pgm:out1", 100),
    );
    publish(&publisher, seam.clear(WarningCode::ProgramDiskPressure));

    let raised = sub.try_recv().unwrap();
    assert!(matches!(
        raised.event.as_ref(),
        Event::HealthWarningRaised(w) if w.code == WarningCode::ProgramDiskPressure
    ));
    let cleared = sub.try_recv().unwrap();
    match cleared.event.as_ref() {
        Event::HealthWarningCleared(w) => {
            assert_eq!(w.code, WarningCode::ProgramDiskPressure);
            assert!(!w.active, "recovery must be unlatched");
            assert_eq!(w.since, 100, "clear keeps the latched raise instant");
        }
        other => panic!("expected HealthWarningCleared, got {other:?}"),
    }
}

#[test]
fn repeat_observations_do_not_churn_the_event_stream() {
    // Coalesced by key: a recorder that keeps observing the same bad state must
    // not re-raise, and a recorder that is already healthy must not re-clear.
    // Capacity comfortably exceeds the 100 events published below, so the
    // subscriber sees the whole stream rather than a drop-oldest window.
    let publisher: EnginePublisher<u64, Event> = EnginePublisher::new(256);
    let mut sub = publisher.subscribe();
    let mut seam = RecordingWarningSeam::new();

    for _ in 0..50 {
        publish(
            &publisher,
            seam.raise(WarningCode::RecordingDropping, "ring full", 1),
        );
        assert_eq!(
            seam.raise(WarningCode::RecordingDropping, "ring full", 1),
            []
        );
        publish(&publisher, seam.clear(WarningCode::RecordingDropping));
        assert_eq!(seam.clear(WarningCode::RecordingDropping), []);
    }

    // 50 raise/clear pairs → exactly 100 wire events, no duplicates.
    let mut seen = 0_u64;
    while sub.try_recv().is_ok() {
        seen += 1;
    }
    assert_eq!(seen, 100);
    assert_eq!(publisher.events.sequence(), 100);
}

#[test]
fn publishing_warnings_never_back_pressures_the_engine() {
    // Invariant #10 re-assertion on this seam: a subscriber that never drains
    // must not slow the recorder's publish path, and it observes drop-oldest
    // (`Lagged`) instead. Invariant #1 rides along: the whole loop is synchronous
    // and bounded-time, so a recorder thread calling it can never stall the
    // output clock.
    let publisher: EnginePublisher<u64, Event> = EnginePublisher::new(8);
    let mut stalled = publisher.subscribe();
    let mut seam = RecordingWarningSeam::new();

    let started = Instant::now();
    for round in 0..2_000_i64 {
        publish(
            &publisher,
            seam.raise(WarningCode::RecordingWriteFailing, "EIO", round),
        );
        publish(&publisher, seam.clear(WarningCode::RecordingWriteFailing));
    }
    let elapsed = started.elapsed();

    assert_eq!(publisher.events.sequence(), 4_000);
    assert!(
        elapsed < Duration::from_secs(5),
        "publishing 4000 warning events to a stalled subscriber took {elapsed:?}; \
         the drop-oldest publisher must stay bounded-time (invariants #1/#10)"
    );
    // The subscriber was never asked to keep up: it lags and drops oldest.
    assert!(
        matches!(stalled.try_recv(), Err(TryRecvError::Lagged(_))),
        "a non-draining subscriber must observe drop-oldest, not back-pressure"
    );
}
