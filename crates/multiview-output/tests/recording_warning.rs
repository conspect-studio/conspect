#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_wrap
)]
//! Recorder health-warning emit-seam contract (REC-11, ADR-0037 / ADR-0035).
//!
//! The seam is the *only* recorder-side coupling to the health surface: a pure,
//! synchronous, bounded state machine that turns "recorder entered/left a bad
//! state" into the wire events the drop-oldest engine publisher carries. It
//! mirrors the `rist.rs` `RistStatsBridge` edge contract (raise once on entry,
//! clear once on recovery, coalesced by code key) and re-asserts invariants #1
//! and #10: it never blocks, never awaits, and its state is bounded by the
//! catalog (invalid input cannot grow it).
//!
//! These tests are deliberately end-to-end at the seam boundary: they assert the
//! exact `Event` variants a publisher will carry, so a caller-side `for event in
//! seam.raise(..) { publisher.publish_event(event) }` is provably correct without
//! this crate depending on `multiview-engine`.

use multiview_events::{Event, HealthWarning, WarningCode, WarningSeverity};
use multiview_output::recording_warning::RecordingWarningSeam;

#[test]
fn releasing_one_recorder_cannot_hide_another_fault() {
    use multiview_output::recording_warning::RecordingWarnings;
    let mut warnings = RecordingWarnings::<2>::default();
    let fault = WarningCode::RecordingWriteFailing;
    assert!(warnings.observe(2, fault, true, 0).is_none());
    assert!(warnings
        .observe(0, WarningCode::SourceFailed, true, 0)
        .is_none());
    assert_eq!(
        raised(&warnings.observe(0, fault, true, 3).unwrap()).since,
        3
    );
    assert_eq!(
        warnings.observe(1, fault, true, 4).unwrap(),
        [] as [multiview_events::Event; 0]
    );
    assert_eq!(
        raised(
            &warnings
                .observe(0, WarningCode::IsoDiskPressure, true, 5)
                .unwrap()
        )
        .since,
        5
    );
    assert_eq!(
        cleared(&warnings.release(0).unwrap()).code,
        WarningCode::IsoDiskPressure
    );
    assert_eq!(
        warnings.release(0).unwrap(),
        [] as [multiview_events::Event; 0]
    );
    assert_eq!(
        cleared(&warnings.observe(1, fault, false, 6).unwrap()).since,
        3
    );
    assert_eq!(
        raised(&warnings.observe(0, fault, true, 7).unwrap()).since,
        7
    );
}

#[test]
fn detail_is_bounded_on_a_utf8_boundary() {
    let mut seam = RecordingWarningSeam::new();
    let detail = format!("{}🔴{}", "x".repeat(255), "y".repeat(1_000_000));
    let events = seam.raise(WarningCode::RecordingDropping, &detail, 10);
    let msg = &raised(&events).message;
    assert!(msg.len() < 512 && msg.ends_with('…'));
}

/// Every code the seam owns, in catalog order.
const RECORDING_CODES: [WarningCode; 5] = [
    WarningCode::IsoDiskPressure,
    WarningCode::ProgramDiskPressure,
    WarningCode::RecordingWriteFailing,
    WarningCode::RecordingDisarmed,
    WarningCode::RecordingDropping,
];

/// Assert a slice is exactly one raised warning and return it.
fn raised(events: &[Event]) -> &HealthWarning {
    assert_eq!(
        events.len(),
        1,
        "expected exactly one event, got {events:?}"
    );
    match &events[0] {
        Event::HealthWarningRaised(w) => w,
        other => panic!("expected HealthWarningRaised, got {other:?}"),
    }
}

/// Assert a slice is exactly one cleared warning and return it.
fn cleared(events: &[Event]) -> &HealthWarning {
    assert_eq!(
        events.len(),
        1,
        "expected exactly one event, got {events:?}"
    );
    match &events[0] {
        Event::HealthWarningCleared(w) => w,
        other => panic!("expected HealthWarningCleared, got {other:?}"),
    }
}

#[test]
fn every_recording_code_raises_one_latched_warning_with_remediation() {
    for code in RECORDING_CODES {
        let mut seam = RecordingWarningSeam::new();
        let events = seam.raise(
            code,
            "iso:cam1 free 2.1 GiB / 100 GiB",
            1_700_000_000_000_000_000,
        );
        let w = raised(&events);
        assert_eq!(w.code, code, "{code:?} must be raised under its own key");
        assert_eq!(w.severity, WarningSeverity::Warning);
        assert_eq!(w.subsystem, "recording");
        assert!(w.active, "{code:?} raise must be latched (active)");
        assert_eq!(w.since, 1_700_000_000_000_000_000);
        assert!(
            !w.remediation.is_empty(),
            "{code:?} must carry operator remediation copy"
        );
        assert!(
            w.message.contains("iso:cam1"),
            "{code:?} message must carry the per-recorder detail: {:?}",
            w.message
        );
        assert!(seam.is_active(code));
        assert_eq!(seam.active_codes(), vec![code]);
    }
}

#[test]
fn repeat_raise_of_the_same_code_is_coalesced() {
    let mut seam = RecordingWarningSeam::new();
    assert_eq!(
        seam.raise(WarningCode::RecordingDropping, "dropped 12", 1)
            .len(),
        1
    );
    // A second bad-state observation must not re-raise: the store keys on the
    // code, and a duplicate raise would churn the operator banner.
    assert_eq!(
        seam.raise(WarningCode::RecordingDropping, "dropped 40", 2),
        []
    );
    assert!(seam.is_active(WarningCode::RecordingDropping));
    assert_eq!(seam.active_codes(), vec![WarningCode::RecordingDropping]);
}

#[test]
fn distinct_codes_raise_independently_and_in_catalog_order() {
    let mut seam = RecordingWarningSeam::new();
    for (i, code) in RECORDING_CODES.into_iter().enumerate() {
        let events = seam.raise(code, "", i as i64);
        assert_eq!(raised(&events).code, code);
    }
    assert_eq!(seam.active_codes(), RECORDING_CODES.to_vec());
}

#[test]
fn clear_emits_one_cleared_warning_sharing_the_latched_since() {
    let mut seam = RecordingWarningSeam::new();
    let raise = seam.raise(WarningCode::IsoDiskPressure, "iso:cam1", 7);
    let latched = raised(&raise).clone();
    let events = seam.clear(WarningCode::IsoDiskPressure);
    let w = cleared(&events);
    assert_eq!(w.code, WarningCode::IsoDiskPressure);
    assert_eq!(w.severity, WarningSeverity::Warning);
    assert_eq!(w.subsystem, latched.subsystem);
    assert!(!w.active, "clear must be unlatched");
    assert_eq!(
        w.since, 7,
        "the cleared event keeps the latched raise instant so the store does not \
         reset the operator-visible `since`"
    );
    assert!(w.remediation.is_empty(), "recovery carries no remediation");
    assert!(!seam.is_active(WarningCode::IsoDiskPressure));
    assert_eq!(seam.active_codes(), []);
}

#[test]
fn every_recording_code_clears_after_it_raises() {
    for code in RECORDING_CODES {
        let mut seam = RecordingWarningSeam::new();
        assert_eq!(seam.raise(code, "detail", 5).len(), 1);
        let events = seam.clear(code);
        assert_eq!(cleared(&events).code, code);
        // Clearing again is a no-op: no duplicate event, never an error.
        assert_eq!(seam.clear(code), []);
        assert!(!seam.is_active(code));
    }
}

#[test]
fn clear_when_never_raised_is_a_noop() {
    let mut seam = RecordingWarningSeam::new();
    for code in RECORDING_CODES {
        assert!(seam.clear(code).is_empty(), "{code:?} was never active");
    }
    assert_eq!(seam.active_codes(), []);
}

#[test]
fn clear_all_clears_every_active_code_once_in_raise_order() {
    let mut seam = RecordingWarningSeam::new();
    // Raise three of five, out of catalog order, to prove order is the order of
    // activation, not of the enum.
    let order = [
        WarningCode::RecordingWriteFailing,
        WarningCode::IsoDiskPressure,
        WarningCode::RecordingDropping,
    ];
    for (i, code) in order.into_iter().enumerate() {
        seam.raise(code, "recovery", i as i64);
    }
    let events = seam.clear_all();
    assert_eq!(events.len(), 3);
    for (event, expected) in events.iter().zip(order) {
        match event {
            Event::HealthWarningCleared(w) => assert_eq!(w.code, expected),
            other => panic!("expected a cleared warning, got {other:?}"),
        }
    }
    assert_eq!(seam.active_codes(), []);
    assert!(seam.clear_all().is_empty(), "an idle seam clears nothing");
}

#[test]
fn a_non_recording_code_is_ignored_and_never_grows_the_seam() {
    // The seam owns exactly the five recording/disk-pressure codes; the
    // compositor/RIST codes belong to their own emitters. Raising a foreign code
    // is a no-op rather than a panic (this is a data-plane code path).
    let mut seam = RecordingWarningSeam::new();
    assert_eq!(
        seam.raise(WarningCode::GpuPresentNoVulkanAdapter, "nope", 1),
        []
    );
    assert_eq!(seam.raise(WarningCode::RistLinkLoss, "nope", 1), []);
    assert!(!seam.is_active(WarningCode::GpuPresentNoVulkanAdapter));
    assert_eq!(seam.active_codes(), []);
    assert_eq!(seam.clear(WarningCode::RistLinkLoss), []);
    assert_eq!(seam.clear_all(), []);
}

#[test]
fn raise_and_clear_paths_are_non_blocking_and_bounded() {
    // Invariant #10 re-assertion on this seam: the raise/clear path is a pure
    // synchronous state transition over a catalog-bounded set — no `.await`, no
    // unbounded queue, no lock shared with the output clock (invariant #1: the
    // recorder calls this off the clock thread; nothing here can stall a tick).
    let mut seam = RecordingWarningSeam::new();
    for round in 0..100_000_i64 {
        for code in RECORDING_CODES {
            let _ = seam.raise(code, "detail", round);
        }
        let _ = seam.clear_all();
    }
    // State never grew past the catalog, whatever the churn.
    assert_eq!(seam.active_codes(), []);
}
