//! Recorder health-warning emit seam (REC-11; ADR-0037 disk-pressure policy,
//! ADR-0035 health-warning surface).
//!
//! The recorder's bad states — disk pressure on the ISO or program volume, a
//! write failure, a latched disarm, and ring overflow — must reach the operator
//! through the same lane as every other capability warning: the
//! `health.warning.raised` / `health.warning.cleared` wire events carried by the
//! **drop-oldest** engine publisher and coalesced by code key in the health
//! store. They must *not* become [`Alert`](multiview_events::Alert)s (ADR-0037:
//! the richer model is the implemented one) and must *not* touch liveness.
//!
//! [`RecordingWarningSeam`] is that coupling, and it is deliberately the *only*
//! one: a pure, synchronous, catalog-bounded state machine that turns a bad-state
//! edge into the exact `Vec<Event>` a publisher carries. It mirrors the
//! `rist.rs` `RistStatsBridge` edge contract — raise once on entry, clear once on
//! recovery — and this crate stays free of any `multiview-engine` dependency
//! (engine → output), so the caller owns the one-line publish loop:
//!
//! ```
//! # use multiview_events::{Event, WarningCode};
//! # use multiview_output::recording_warning::RecordingWarningSeam;
//! # fn publish(_events: Vec<Event>) {}
//! let mut seam = RecordingWarningSeam::new();
//! for event in seam.raise(WarningCode::IsoDiskPressure, "iso:cam1 free 2.1 GiB", 42) {
//!     publish(vec![event]);
//! }
//! ```
//!
//! # Invariants
//!
//! - **#1 (output clock):** every method is a bounded in-memory state transition
//!   with no lock, no I/O and no `.await`; the recorder calls it off the clock
//!   thread, so nothing here can stall a tick.
//! - **#10 (isolation):** the seam never blocks and never queues. It returns the
//!   events to publish and forgets them; the publisher it feeds is the existing
//!   bounded drop-oldest stream, so a slow subscriber cannot back-pressure the
//!   engine. State is bounded by the catalog — a repeated raise, a clear of an
//!   inactive code, or a foreign code cannot grow it.

use multiview_events::{Event, HealthWarning, WarningCode, WarningSeverity};

/// The subsystem every code in this seam belongs to.
const SUBSYSTEM: &str = "recording";

/// Canonical operator copy for one recorder code: the base message and the
/// concrete remediation. `None` for a code this seam does not own.
///
/// This is the single copy source for REC-11; the `Alert` model is deliberately
/// not used (ADR-0037). Thresholds named in the copy are the policy defaults
/// (`min_free`, `stop_at_pct`, capped-exponential write back-off) — the seam
/// does not re-derive them, it reports the recorder's decision.
fn copy_for(code: WarningCode) -> Option<Copy> {
    match code {
        WarningCode::IsoDiskPressure => Some(Copy {
            message: "ISO recording disarmed: the recording volume is under disk pressure \
                      (free below min_free, or used% at/over stop_at_pct)",
            remediation:
                "Free space on the recording volume. Check the retention policy before re-arming.",
        }),
        WarningCode::ProgramDiskPressure => Some(Copy {
            message: "Program recording disarmed: the recording volume is under disk pressure \
                      (free below min_free, or used% at/over stop_at_pct)",
            remediation:
                "Free space on the recording volume. Check the retention policy before re-arming.",
        }),
        WarningCode::RecordingWriteFailing => Some(Copy {
            message: "Recording paused: a write to the recording volume failed; retrying \
                      with capped exponential back-off",
            remediation: "Check that the recording volume is mounted and writable.",
        }),
        WarningCode::RecordingDisarmed => Some(Copy {
            message: "Recording disarmed: storage capacity could not be verified, disk pressure is high, or a write failed",
            remediation: "Check the storage mount, capacity and write access, then re-arm recording.",
        }),
        WarningCode::RecordingDropping => Some(Copy {
            message: "Recording is dropping data: the drop-oldest ring overflowed because \
                      the recording volume cannot keep up",
            remediation: "Reduce the number of recorded streams, or use faster storage.",
        }),
        _ => None,
    }
}

/// One entry of the canonical copy catalog.
struct Copy {
    /// The human-readable condition, without per-instance detail.
    message: &'static str,
    /// The operator remediation for the condition.
    remediation: &'static str,
}

/// Latched recorder health-warning state machine (REC-11).
///
/// Holds at most one latched [`HealthWarning`] per recorder code — five in
/// total — in activation order, and converts bad-state edges into the wire
/// events the drop-oldest publisher carries. A repeated raise of an active code
/// and a clear of an inactive code are both no-ops that emit nothing, so the
/// event stream carries one raise and one clear per real edge (the health store
/// coalesces on [`HealthWarning::key`]).
#[derive(Debug, Default)]
pub struct RecordingWarningSeam {
    /// Active warnings in activation order (never more than the catalog size).
    active: Vec<HealthWarning>,
}

impl RecordingWarningSeam {
    /// A seam with nothing latched.
    #[must_use]
    pub const fn new() -> Self {
        Self { active: Vec::new() }
    }

    /// Whether `code` is currently latched.
    #[must_use]
    pub fn is_active(&self, code: WarningCode) -> bool {
        self.active.iter().any(|warning| warning.code == code)
    }

    /// The active codes, in the order they were raised.
    #[must_use]
    pub fn active_codes(&self) -> Vec<WarningCode> {
        self.active.iter().map(|warning| warning.code).collect()
    }

    /// Record that the recorder entered the bad state named by `code`.
    ///
    /// `detail` must be safe for all health subscribers (no paths or secrets).
    /// At most 256 UTF-8 bytes are copied, plus a truncation marker. It
    /// carries the per-instance facts the catalog table lists for the
    /// code (location + free/total, attempt #/next delay/errno class, latch
    /// reason, dropped count); it is appended to the canonical message when
    /// non-empty. `since` is the engine monotonic nanosecond instant of the
    /// first raise — the store keeps it for the lifetime of the latch.
    ///
    /// Returns exactly one [`Event::HealthWarningRaised`] on a fresh edge, or an
    /// empty vector when the code is already latched or is not a recorder code
    /// (a foreign code is ignored, never a panic: this is a data-plane path).
    pub fn raise(&mut self, code: WarningCode, detail: &str, since: i64) -> Vec<Event> {
        let Some(copy) = copy_for(code) else {
            return Vec::new();
        };
        if self.is_active(code) {
            return Vec::new();
        }
        let message = if detail.is_empty() {
            copy.message.to_owned()
        } else if detail.len() > 256 {
            let prefix = (253..=256)
                .rev()
                .find_map(|end| detail.get(..end))
                .unwrap_or_default();
            format!("{} — {prefix}…", copy.message)
        } else {
            format!("{} — {detail}", copy.message)
        };
        let warning = HealthWarning {
            code,
            severity: WarningSeverity::Warning,
            subsystem: SUBSYSTEM.to_owned(),
            message,
            remediation: copy.remediation.to_owned(),
            since,
            active: true,
        };
        self.active.push(warning.clone());
        vec![Event::HealthWarningRaised(warning)]
    }

    /// Record that the recorder left the bad state named by `code`.
    ///
    /// Returns exactly one [`Event::HealthWarningCleared`] when the code was
    /// latched. The cleared warning keeps the latched raise's `code`,
    /// `severity`, `subsystem` and — importantly — its `since`, so the store
    /// does not reset the operator-visible age at recovery; `message` becomes
    /// the recovery line and `remediation` is emptied. Clearing an inactive or
    /// foreign code is a no-op.
    pub fn clear(&mut self, code: WarningCode) -> Vec<Event> {
        if copy_for(code).is_none() {
            return Vec::new();
        }
        let Some(index) = self.active.iter().position(|warning| warning.code == code) else {
            return Vec::new();
        };
        let latched = self.active.remove(index);
        vec![Event::HealthWarningCleared(cleared(&latched))]
    }

    /// Record recovery from every latched state (auto-resume, or a full
    /// recorder restart). Returns one [`Event::HealthWarningCleared`] per active
    /// code, in activation order; an idle seam returns an empty vector.
    pub fn clear_all(&mut self) -> Vec<Event> {
        let mut events = Vec::with_capacity(self.active.len());
        for latched in self.active.drain(..) {
            events.push(Event::HealthWarningCleared(cleared(&latched)));
        }
        events
    }
}

/// Build the cleared counterpart of a latched warning.
fn cleared(latched: &HealthWarning) -> HealthWarning {
    HealthWarning {
        code: latched.code,
        severity: latched.severity,
        subsystem: latched.subsystem.clone(),
        message: format!("Recording warning `{}` cleared", latched.code.as_str()),
        remediation: String::new(),
        since: latched.since,
        active: false,
    }
}

/// Off-clock owner for a fixed set of recorder slots. The health store
/// deduplicates by code, not recorder. Only the first failing slot raises
/// and only the last recovery clears. Details are aggregate-safe: the first
/// failing recorder might recover before the others. Release a slot with
/// [`Self::release`] before reassigning it. No recorder identities are held.
#[derive(Debug)]
pub struct RecordingWarnings<const N: usize> {
    slots: [u8; N],
    edges: RecordingWarningSeam,
}

const CODES: [WarningCode; 5] = [
    WarningCode::IsoDiskPressure,
    WarningCode::ProgramDiskPressure,
    WarningCode::RecordingWriteFailing,
    WarningCode::RecordingDisarmed,
    WarningCode::RecordingDropping,
];

impl<const N: usize> Default for RecordingWarnings<N> {
    fn default() -> Self {
        Self {
            slots: [0; N],
            edges: RecordingWarningSeam::new(),
        }
    }
}

impl<const N: usize> RecordingWarnings<N> {
    /// Update a condition. `None` rejects an unknown slot or foreign code;
    /// `Some` contains zero or one events for the off-clock publisher.
    pub fn observe(
        &mut self,
        slot: usize,
        code: WarningCode,
        active: bool,
        since: i64,
    ) -> Option<Vec<Event>> {
        let bit = 1u8 << CODES.iter().position(|c| *c == code)?;
        let state = self.slots.get_mut(slot)?;
        if active {
            *state |= bit;
            Some(self.edges.raise(code, "", since))
        } else {
            *state &= !bit;
            if self.slots.iter().any(|s| s & bit != 0) {
                Some(Vec::new())
            } else {
                Some(self.edges.clear(code))
            }
        }
    }

    /// Remove all observations for one recorder, not other recorders' faults.
    /// Returns `None` for a slot outside the fixed budget.
    pub fn release(&mut self, slot: usize) -> Option<Vec<Event>> {
        let mut events = Vec::new();
        for code in CODES {
            events.extend(self.observe(slot, code, false, 0)?);
        }
        Some(events)
    }
}
