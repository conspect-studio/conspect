#![allow(clippy::unwrap_used)]
use multiview_config::recording::DiskPolicy;
use multiview_engine::recording_disk::{DiskAdmission, DiskDecision, RecordingKind};
use multiview_events::{Event, WarningCode};
use multiview_output::recording_warning::RecordingWarnings;
use multiview_telemetry::recording_disk::DiskSpace;

const GIB: u64 = 1 << 30;

#[test]
fn failed_writer_probe_disarms_and_publishes_no_path() {
    use multiview_telemetry::recording_disk::probe;
    use std::path::Path;
    let sample = std::thread::spawn(|| probe(Path::new("private-destination\0invalid")))
        .join()
        .unwrap();
    let mut guard = DiskAdmission::new(DiskPolicy::new(1, 90), RecordingKind::Iso).unwrap();
    assert_eq!(guard.check(sample), DiskDecision::Disarm);
    let mut owner = RecordingWarnings::<1>::default();
    let events = guard.warnings(&mut owner, 0, 1).unwrap();
    assert!(matches!(events.as_slice(), [Event::HealthWarningRaised(w)]
        if w.code == WarningCode::RecordingDisarmed && !w.message.contains("private-destination")));
    assert_eq!(guard.warnings(&mut owner, 0, 2).unwrap(), []);
    assert!(guard.warnings(&mut owner, 1, 3).is_none());
}

fn space(avail_bytes: u64, total_bytes: u64) -> DiskSpace {
    DiskSpace {
        avail_bytes,
        total_bytes,
    }
}

#[test]
fn exact_edges_survive_fractional_percent_and_flapping() {
    let mut guard = DiskAdmission::new(DiskPolicy::new(1, 90), RecordingKind::Iso).unwrap();
    let total = 100 * GIB;
    assert_eq!(
        guard.check(Some(space(10 * GIB + 1, total))),
        DiskDecision::Allow
    );
    assert_eq!(
        guard.check(Some(space(10 * GIB, total))),
        DiskDecision::Pause
    );
    for i in 0..100_000 {
        assert_eq!(
            guard.check(Some(space(
                if i % 2 == 0 { 15 * GIB - 1 } else { 10 * GIB },
                total
            ))),
            DiskDecision::Pause
        );
    }
    assert_eq!(
        guard.check(Some(space(15 * GIB, total))),
        DiskDecision::Allow
    );
}

#[test]
fn byte_floor_cannot_be_overruled_by_percent_or_rearm() {
    let mut guard = DiskAdmission::new(DiskPolicy::new(30, 90), RecordingKind::Program).unwrap();
    let total = 100 * GIB;
    assert_eq!(
        guard.check(Some(space(30 * GIB, total))),
        DiskDecision::Allow
    );
    assert_eq!(
        guard.check(Some(space(30 * GIB - 1, total))),
        DiskDecision::Pause
    );
    assert_eq!(guard.check(None), DiskDecision::Disarm);
    assert_eq!(
        guard.rearm(Some(space(30 * GIB - 1, total))),
        DiskDecision::Disarm
    );
    assert_eq!(
        guard.check(Some(space(31 * GIB, total))),
        DiskDecision::Disarm
    );
    assert_eq!(
        guard.rearm(Some(space(30 * GIB, total))),
        DiskDecision::Allow
    );
}

#[test]
fn malformed_capacity_fails_closed_and_extreme_products_do_not_wrap() {
    for invalid in [
        None,
        Some(space(0, 0)),
        Some(space(2, 1)),
        Some(space(u64::MAX, u64::MAX)),
    ] {
        let mut g = DiskAdmission::new(DiskPolicy::new(1, 90), RecordingKind::Program).unwrap();
        assert_eq!(g.check(invalid), DiskDecision::Disarm);
        assert_eq!(
            g.rearm(Some(space(15 * GIB - 1, 100 * GIB))),
            DiskDecision::Disarm
        );
        assert_eq!(
            g.rearm(Some(space(15 * GIB, 100 * GIB))),
            DiskDecision::Allow
        );
        let total = u64::MAX - 15;
        assert_eq!(
            g.check(Some(space(total / 10 + 1, total))),
            DiskDecision::Allow
        );
        assert_eq!(g.check(Some(space(total / 10, total))), DiskDecision::Pause);
    }
    let mut bad = DiskPolicy::new(1, 90);
    bad.resume_hysteresis_pct = 0;
    for policy in [
        bad,
        DiskPolicy::new(0, 90),
        DiskPolicy::new(1, 100),
        DiskPolicy::new(u64::MAX, 90),
    ] {
        assert!(DiskAdmission::new(policy, RecordingKind::Iso).is_none());
    }
}

#[test]
fn sensor_loss_does_not_clear_pressure_or_auto_rearm() {
    let mut owner = RecordingWarnings::<2>::default();
    for (slot, kind, code) in [
        (0, RecordingKind::Iso, WarningCode::IsoDiskPressure),
        (1, RecordingKind::Program, WarningCode::ProgramDiskPressure),
    ] {
        let mut g = DiskAdmission::new(DiskPolicy::new(1, 90), kind).unwrap();
        assert_eq!(g.check(Some(space(0, 100 * GIB))), DiskDecision::Pause);
        assert!(
            matches!(g.warnings(&mut owner,slot,1).unwrap().as_slice(),[Event::HealthWarningRaised(w)] if w.code==code)
        );
        assert_eq!(g.check(None), DiskDecision::Disarm);
        assert!(
            matches!(g.warnings(&mut owner,slot,2).unwrap().as_slice(),[Event::HealthWarningRaised(w)] if w.code==WarningCode::RecordingDisarmed)
        );
        assert_eq!(
            g.check(Some(space(20 * GIB, 100 * GIB))),
            DiskDecision::Disarm
        );
        assert!(
            matches!(g.warnings(&mut owner,slot,3).unwrap().as_slice(),[Event::HealthWarningCleared(w)] if w.code==code && w.since==1)
        );
        assert_eq!(
            g.rearm(Some(space(20 * GIB, 100 * GIB))),
            DiskDecision::Allow
        );
        assert!(
            matches!(g.warnings(&mut owner,slot,4).unwrap().as_slice(),[Event::HealthWarningCleared(w)] if w.code==WarningCode::RecordingDisarmed && w.since==2)
        );
    }
}
