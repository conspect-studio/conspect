//! REC-7 policy for an off-clock recorder worker. No filesystem access here.
//! See `docs/architecture/recorder-disk-admission.md` for caller obligations.

use multiview_config::recording::DiskPolicy;
use multiview_events::{Event, WarningCode};
use multiview_output::recording_warning::RecordingWarnings;
use multiview_telemetry::recording_disk::{valid, DiskSpace};

/// Which capacity warning applies to this recorder.
#[derive(Debug, Clone, Copy)]
pub enum RecordingKind {
    /// Isolated source.
    Iso,
    /// Composited output.
    Program,
}

/// Disk gate only; other admission checks are still required.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub enum DiskDecision {
    /// Enough capacity for an open attempt.
    Allow,
    /// Skip this open, and retry after pressure subsides.
    Pause,
    /// Do not open again without explicit re-arm.
    Disarm,
}

/// Keep one guard per recorder over the full pause/retry lifecycle.
#[derive(Debug)]
pub struct DiskAdmission {
    policy: DiskPolicy,
    pressure_code: WarningCode,
    pressure: bool,
    disarmed: bool,
}

impl DiskAdmission {
    /// Reject unvalidated or unrepresentable thresholds before allocating a slot.
    #[must_use]
    pub fn new(policy: DiskPolicy, kind: RecordingKind) -> Option<Self> {
        if !(1..=99).contains(&policy.stop_pct())
            || !(1..=99).contains(&policy.resume_hysteresis_pct)
            || matches!(policy.min_free_bytes(), 0 | u64::MAX)
        {
            return None;
        }
        let pressure_code = match kind {
            RecordingKind::Iso => WarningCode::IsoDiskPressure,
            RecordingKind::Program => WarningCode::ProgramDiskPressure,
        };
        Some(Self {
            policy,
            pressure_code,
            pressure: false,
            disarmed: false,
        })
    }

    /// Supply a fresh probe of the destination at every segment open.
    pub fn check(&mut self, sample: Option<DiskSpace>) -> DiskDecision {
        self.evaluate(sample, false)
    }

    /// Explicit operator re-arm. A lost sensor requires a recovered sample,
    /// even if a previous retry observed enough space.
    pub fn rearm(&mut self, sample: Option<DiskSpace>) -> DiskDecision {
        self.evaluate(sample, true)
    }

    fn evaluate(&mut self, sample: Option<DiskSpace>, rearm: bool) -> DiskDecision {
        let Some(space) = sample.filter(valid) else {
            self.disarmed = true;
            return DiskDecision::Disarm;
        };
        let used = u128::from(space.total_bytes - space.avail_bytes) * 100;
        let threshold = |percent: u8| u128::from(percent) * u128::from(space.total_bytes);
        let insufficient = space.avail_bytes < self.policy.min_free_bytes();
        let recovered = !insufficient && used <= threshold(self.policy.resume_pct());
        self.pressure = insufficient
            || used >= threshold(self.policy.stop_pct())
            || (self.pressure && !recovered);
        if rearm && recovered {
            self.disarmed = false;
        }
        if self.disarmed {
            DiskDecision::Disarm
        } else if self.pressure {
            DiskDecision::Pause
        } else {
            DiskDecision::Allow
        }
    }

    /// Reconcile both fault conditions after each decision, using the same
    /// fixed slot until release. No filesystem paths reach health subscribers.
    /// `None` means the owner has no such slot. Other faults that require a
    /// latched disarm must use separate slots so recovery cannot mask them.
    #[must_use]
    pub fn warnings<const N: usize>(
        &self,
        owner: &mut RecordingWarnings<N>,
        slot: usize,
        since: i64,
    ) -> Option<Vec<Event>> {
        let mut events = owner.observe(slot, self.pressure_code, self.pressure, since)?;
        events.extend(owner.observe(slot, WarningCode::RecordingDisarmed, self.disarmed, since)?);
        Some(events)
    }
}
