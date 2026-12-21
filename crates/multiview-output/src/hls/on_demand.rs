//! Independent pacing and hardware admission for source HLS workers.
mod sessions;
pub use sessions::*;
use std::time::Duration;

use std::sync::{Arc, Mutex, PoisonError};

/// Ticks the loop may run late before it skips rather than catches up.
const MAX_LAG_TICKS: u64 = 2;
/// What the tick loop should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickStep {
    /// Too early: sleep this long.
    Wait(Duration),
    /// Emit `tick`, having skipped `skipped` ticks to reach it.
    Emit {
        /// The tick to stamp.
        tick: u64,
        /// Ticks passed over.
        skipped: u64,
    },
}

/// The session's tick counter. Deadlines are exact integer nanoseconds from
/// the start, so nothing accumulates and no float rate exists.
#[derive(Debug, Clone, Copy)]
pub struct TickClock {
    fps: u32,
    next: u64,
}

impl TickClock {
    /// A clock at tick 0.
    #[must_use]
    pub const fn new(fps: u32) -> Option<Self> {
        match fps {
            24 | 25 | 30 => Some(Self { fps, next: 0 }),
            _ => None,
        }
    }

    fn deadline_nanos(&self, tick: u64) -> u128 {
        u128::from(tick) * 1_000_000_000 / u128::from(self.fps)
    }

    /// Advance given the time since the session started.
    pub fn step(&mut self, elapsed: Duration) -> TickStep {
        let now = elapsed.as_nanos();
        let deadline = self.deadline_nanos(self.next);
        if now < deadline {
            let wait = u64::try_from(deadline - now).unwrap_or(u64::MAX);
            return TickStep::Wait(Duration::from_nanos(wait));
        }
        // Invert floor(tick * 1e9 / fps), including the fractional-ns
        // boundary itself. Duration::MAX * 30 still fits in u128.
        let due = u64::try_from(((now + 1) * u128::from(self.fps) - 1) / 1_000_000_000)
            .unwrap_or(u64::MAX);
        let tick = if due > self.next.saturating_add(MAX_LAG_TICKS) {
            due
        } else {
            self.next
        };
        let skipped = tick - self.next;
        self.next = tick.saturating_add(1);
        TickStep::Emit { tick, skipped }
    }
}

/// The figures a hardware encoder decision rests on.
#[derive(Debug, Clone, Copy)]
struct HardwareAsk {
    /// Whether policy allows hardware at all.
    pub allowed: bool,
    /// Hardware sessions on-demand already holds.
    pub held: usize,
    /// The on-demand hardware session limit.
    pub max_held: usize,
    /// Sessions the driver reports across the host, if it reports them.
    pub measured: Option<u32>,
    /// Whether the program encoder holds a hardware session.
    pub program: bool,
    /// The host's session limit.
    pub ceiling: u32,
    /// Sessions kept free for the program encoder.
    pub reserved: u32,
}

/// Whether one more hardware session leaves the program encoder its reserve.
/// Count driver use in addition to local plans; the two may overlap.
#[must_use]
fn admit_hardware(ask: HardwareAsk) -> bool {
    // The probe cannot distinguish unrelated processes from our pending
    // opens. Charge both conservatively, including a not-yet-open Program.
    let used = u64::from(ask.measured.unwrap_or(0))
        + u64::from(u32::try_from(ask.held).unwrap_or(u32::MAX))
        + u64::from(ask.program);
    ask.allowed
        && ask.held < ask.max_held
        && used + 1 + u64::from(ask.reserved) <= u64::from(ask.ceiling)
}

/// Shared by the run's source encoders, never consulted by the Program clock.
pub struct HardwareBudget {
    held: Arc<Mutex<usize>>,
    program: bool,
}

/// Keep this token until the native encoder has actually closed, even on cancellation.
#[must_use]
pub struct HardwareLease(Arc<Mutex<usize>>);

impl Drop for HardwareLease {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
    }
}

impl HardwareBudget {
    /// Count planned Program use before it opens, regardless of startup order.
    #[must_use]
    pub fn new(program: bool) -> Self {
        Self {
            held: Arc::default(),
            program,
        }
    }

    /// Zero local slots disables hardware. Sample driver usage off the clock.
    /// The driver may not see pending opens: conservatively charge local leases
    /// on top of its reading. This can refuse a slot but never spends one twice.
    pub fn acquire(
        &self,
        max_held: usize,
        ceiling: u32,
        reserved: u32,
        measure: impl FnOnce() -> Option<u32>,
    ) -> Option<HardwareLease> {
        if max_held == 0 {
            return None;
        }
        let measured = measure();
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if !admit_hardware(HardwareAsk {
            allowed: true,
            held: *held,
            max_held,
            measured,
            program: self.program,
            ceiling,
            reserved,
        }) {
            return None;
        }
        *held += 1;
        Some(HardwareLease(Arc::clone(&self.held)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn clock_emits_every_tick_on_exact_deadlines() {
        let mut clock = TickClock::new(30).unwrap();
        for tick in 0..3000_u64 {
            let at = Duration::from_nanos(tick * 1_000_000_000 / 30);
            assert_eq!(clock.step(at), TickStep::Emit { tick, skipped: 0 });
        }
        assert!(matches!(
            clock.step(Duration::from_nanos(3000 * 1_000_000_000 / 30 - 1)),
            TickStep::Wait(_)
        ));
    }

    #[test]
    fn clock_skips_whole_ticks_when_far_behind_and_never_repeats() {
        let mut clock = TickClock::new(25).unwrap();
        assert_eq!(
            clock.step(Duration::ZERO),
            TickStep::Emit {
                tick: 0,
                skipped: 0
            }
        );
        // One tick late: catch up without skipping.
        assert_eq!(
            clock.step(Duration::from_millis(80)),
            TickStep::Emit {
                tick: 1,
                skipped: 0
            }
        );
        assert_eq!(
            clock.step(Duration::from_secs(4)),
            TickStep::Emit {
                tick: 100,
                skipped: 98
            }
        );
        assert!(matches!(
            clock.step(Duration::from_secs(4)),
            TickStep::Wait(_)
        ));
    }

    fn ask() -> HardwareAsk {
        HardwareAsk {
            allowed: true,
            held: 0,
            max_held: 1,
            measured: None,
            program: true,
            ceiling: 3,
            reserved: 1,
        }
    }

    #[test]
    fn hardware_is_granted_only_while_the_program_keeps_its_reserve() {
        assert!(admit_hardware(ask()));
        for (why, refused) in [
            (
                "policy",
                HardwareAsk {
                    allowed: false,
                    ..ask()
                },
            ),
            ("on-demand limit", HardwareAsk { held: 1, ..ask() }),
            (
                "no room",
                HardwareAsk {
                    ceiling: 2,
                    ..ask()
                },
            ),
            (
                "driver says full",
                HardwareAsk {
                    measured: Some(2),
                    ..ask()
                },
            ),
            (
                "reserve",
                HardwareAsk {
                    reserved: 2,
                    ..ask()
                },
            ),
        ] {
            assert!(!admit_hardware(refused), "{why}");
        }
        // A driver reading lower than our own count cannot talk us past it.
        assert!(!admit_hardware(HardwareAsk {
            held: 1,
            max_held: 4,
            measured: Some(0),
            ..ask()
        }));
    }

    #[test]
    fn late_fractional_deadlines_drop_to_the_exact_due_tick() {
        assert!(TickClock::new(0).is_none());
        assert!(TickClock::new(29).is_none());
        for fps in [24, 25, 30] {
            let mut clock = TickClock::new(fps).unwrap();
            let mut next = 0;
            for tick in (7..100_000_u64).step_by(7) {
                let at = Duration::from_nanos(tick * 1_000_000_000 / u64::from(fps));
                assert_eq!(
                    clock.step(at),
                    TickStep::Emit {
                        tick,
                        skipped: tick - next
                    }
                );
                assert!(matches!(clock.step(at), TickStep::Wait(_)));
                next = tick + 1;
            }
        }
    }

    #[test]
    fn reserve_does_not_wrap_or_double_spend_a_driver_sample() {
        assert!(!admit_hardware(HardwareAsk {
            measured: Some(u32::MAX),
            ceiling: u32::MAX,
            ..ask()
        }));
        let budget = HardwareBudget::new(true);
        assert!(budget.acquire(8, 5, 1, || Some(3)).is_none());
        let mut probed = false;
        let disabled = budget.acquire(0, 5, 1, || {
            probed = true;
            Some(0)
        });
        assert!(disabled.is_none());
        assert!(!probed);
        std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for _ in 0..16 {
                workers.push(scope.spawn(|| budget.acquire(8, 6, 1, || Some(3))));
            }
            let leases: Vec<_> = workers
                .into_iter()
                .filter_map(|w| w.join().unwrap())
                .collect();
            assert_eq!(leases.len(), 1);
            assert!(budget.acquire(8, 6, 1, || Some(3)).is_none());
        });
        assert!(budget.acquire(8, 6, 1, || Some(3)).is_some());
    }
}
