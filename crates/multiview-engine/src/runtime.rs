//! The integrated engine **runtime driver loop** (invariant #1, with #10).
//!
//! [`EngineRuntime`] is the one component that *owns the tick loop*. Given the
//! fixed-cadence [`OutputClock`], the [`CompositorDrive`], the outbound
//! [`EnginePublisher`] (invariant #10 isolation), and an injected
//! [`TimeSource`], it does — forever, until stopped — exactly this per tick:
//!
//! 1. **Pace to wall-clock.** Compute the absolute deadline of the next tick
//!    (`seed + pts_at(index)`; derived from the integer tick counter, never
//!    accumulated) and wait until the [`TimeSource`] reaches it via the injected
//!    [`Pacer`]. Because deadlines are absolute, OS sleep jitter cannot cause
//!    cumulative drift (ADR-T001).
//! 2. **Advance the clock.** [`OutputClock::tick`] yields the next [`Tick`] with
//!    its exact `out_pts = f(tick)`.
//! 3. **Sample + compose one frame.** [`CompositorDrive::compose`] reads each
//!    tile's last-good frame (or `NoSignal` slate) *without blocking* and
//!    produces exactly one valid composited frame for the tick.
//! 4. **Publish outward.** The composited frame's state snapshot goes to the
//!    wait-free latest-state slot, and a per-tick event to the drop-oldest
//!    broadcast. Both publish paths are physically incapable of being blocked by
//!    a consumer (invariant #10).
//!
//! The loop **never `.await`s an input or a consumer**: inputs are sampled from
//! lock-free stores, and publishing is non-blocking. The only thing it awaits is
//! the *pacer* (the wall-clock deadline) — which depends on nothing but the tick
//! counter and the injected time source. That is precisely what makes the output
//! "one frame per tick, on schedule, forever, independent of inputs and clients."
//!
//! ## Pacing seam
//!
//! Pacing is injected via the [`Pacer`] trait so the same loop runs two ways:
//!
//! * Production wires [`RealtimePacer`] over a [`MonotonicTimeSource`](crate::clock::MonotonicTimeSource): the wait
//!   becomes a real [`tokio::time::sleep`] until the deadline.
//! * Tests wire [`CooperativePacer`] over a [`ManualTimeSource`](crate::clock::ManualTimeSource): the wait
//!   becomes a cooperative [`tokio::task::yield_now`] spin until the (manually
//!   advanced) source reaches the deadline — **no real sleeps, fully
//!   deterministic**.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use multiview_compositor::pipeline::Nv12Image;

use crate::clock::{OutputClock, Tick, TimeSource};
use crate::drive::{CompositedFrame, CompositorDrive};
use crate::isolation::EnginePublisher;

/// The maximum number of last-good **repeats** the drive loop emits in a single
/// iteration before it gives up frame-by-frame catch-up and **resyncs** the clock
/// to wall-clock in one [`OutputClock::skip_to`] step (ADR-T018).
///
/// Sustained moderate overload (the common contended-host case) falls only a few
/// ticks behind per iteration, far under this cap, so it is backfilled with a
/// **contiguous** run of last-good repeats — no PTS gap. Only a *pathological*
/// one-off time jump (a multi-second deschedule, a VM pause/migration where
/// `CLOCK_MONOTONIC` leaps) exceeds the cap; there the loop emits at most this
/// many repeats then jumps the counter to the wall-clock index, accepting one
/// bounded discontinuity rather than an unbounded burst (and never spinning).
/// 120 ticks is ~4 s at 30 fps / ~2 s at 60 fps of held last-good before resync.
pub const MAX_REPEATS_PER_TICK: u32 = 120;

/// The most last-good **repeats** the cadence-hold path emits before it runs the
/// per-tick control hook again (#143, invariants #1 + #10).
///
/// The control hook (the management plane's command drain) normally runs once
/// per fresh compose. A catch-up burst emits only repeats, so without this bound
/// a slow per-tick stage could keep the loop in repeat bursts and starve command
/// drain for up to [`MAX_REPEATS_PER_TICK`] ticks per burst, burst after burst.
/// With it, the hook runs at least once every `MAX_REPEATS_BETWEEN_CONTROL + 1`
/// emitted ticks **regardless of stage cost**. 8 ticks is 320 ms at 25 fps /
/// 133 ms at 60 fps of worst-case command latency under overload; the hook is
/// O(1) per call, so the extra calls cost nothing measurable.
pub const MAX_REPEATS_BETWEEN_CONTROL: u32 = 8;

/// The longest a [`RealtimePacer`] sleeps in one step before re-checking the
/// [`StopSignal`]. This deliberately bounds stop-observation latency to ~one
/// poll interval (~10 ms) **regardless of clock state** — even a deadline the
/// clock has not yet reached (a paused/jumped clock, or a CPU-contended host
/// whose wall-clock has not advanced a whole period). Because it is shorter
/// than every broadcast tick period (16.7 ms at 60 fps .. 41.7 ms at 24 fps),
/// a normal one-tick wait is intentionally split into ~2-5 of these sleeps —
/// cheap (each step is an allocation-free timer registration) and what keeps
/// shutdown prompt on an unreachable deadline (ADR-T018, the fix for the CI
/// ~37-min "hang"). The cap adds no delay of its own: each step sleeps
/// `min(remaining, cap)`, so the final step is sized to the exact time left and
/// the wait ends once the clock reaches the deadline — as with a single uncapped
/// sleep, subject only to the tokio timer's normal wake latency.
const PACER_STOP_POLL: Duration = Duration::from_millis(10);

/// How often a handoff successor re-checks for its predecessor's cut while it
/// waits. Well under one period at every broadcast cadence, so the successor
/// sees the cut (chosen [`HANDOFF_LEAD_TICKS`] ahead) long before it is due.
const HANDOFF_POLL: Duration = Duration::from_millis(1);

/// How the runtime waits for a tick's wall-clock deadline.
///
/// The runtime computes the absolute deadline (on the [`TimeSource`] timeline)
/// of each tick and asks the pacer to wait for it. The pacer **must not** block
/// the executor thread; it returns once the time source has reached (or passed)
/// the deadline **or** the [`StopSignal`] is raised — whichever comes first. Two
/// implementations cover production and deterministic tests (see the module docs).
pub trait Pacer {
    /// Wait until `source.now_nanos() >= deadline_nanos`, cooperatively, **or
    /// until `stop` is raised** — whichever happens first.
    ///
    /// Honouring `stop` here is load-bearing for invariant #1's shutdown
    /// contract: the drive loop parks in this wait between ticks, so a pacer that
    /// ignored `stop` would spin/sleep on an unreachable deadline forever once the
    /// clock is frozen or merely slow (a contended host), and the loop could never
    /// observe the stop. The pacer therefore returns promptly (within
    /// `PACER_STOP_POLL` for the real pacer; a single cooperative yield for the
    /// test pacer) once `stop` is set; the caller re-checks `stop` immediately
    /// after and returns without composing an unwanted tick.
    ///
    /// The returned future is **`Send`** so an [`EngineRuntime`] driving this
    /// pacer can run on a `tokio::spawn`ed task — exactly what MP-1's
    /// [`ProgramSet`](crate::ProgramSet) needs to run N programs concurrently, each
    /// on its own task. Both production ([`RealtimePacer`]) and test
    /// ([`CooperativePacer`]) waits are `Send` (a `tokio::time::sleep` /
    /// `yield_now` over a `Send + Sync` [`TimeSource`]).
    fn wait_until(
        &self,
        deadline_nanos: i64,
        source: &dyn TimeSource,
        stop: &StopSignal,
    ) -> impl std::future::Future<Output = ()> + Send;
}

/// Production pacer: waits for the tick's absolute deadline.
///
/// On a dedicated output-clock thread ([`crate::clock_thread::spawn`], the
/// production topology since #311) it blocks that thread in
/// [`crate::clock_thread::sleep_until`] (`clock_nanosleep(TIMER_ABSTIME)` on
/// Linux, a sleep-then-spin fallback elsewhere). Off a clock thread (tests and
/// tools that still drive a runtime on a tokio task) it is a real
/// [`tokio::time::sleep`] until the deadline, as before.
///
/// Computes the remaining duration from the time source and sleeps it (in steps
/// of at most `PACER_STOP_POLL` so a raised [`StopSignal`] is observed
/// promptly); on wakeup it re-checks (a spurious early wake or accumulated
/// rounding never advances the tick before its deadline). Paused-time aware, so
/// it also works under `tokio::time::pause`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RealtimePacer;

impl Pacer for RealtimePacer {
    async fn wait_until(&self, deadline_nanos: i64, source: &dyn TimeSource, stop: &StopSignal) {
        // On a dedicated output-clock thread (#311, ADR-0109) wait with the
        // blocking absolute-deadline sleep: no runtime timer wheel, no
        // scheduler hop, and nothing else on that thread to block. Anywhere
        // else (a tokio worker) keep the async sleep below — a blocking sleep
        // there would stall every other task on the worker.
        if crate::clock_thread::on_clock_thread() {
            crate::clock_thread::sleep_until(deadline_nanos, source, stop);
            return;
        }
        loop {
            if stop.is_stopped() {
                return;
            }
            let now = source.now_nanos();
            let remaining = deadline_nanos.saturating_sub(now);
            if remaining <= 0 {
                return;
            }
            let nanos = u64::try_from(remaining).unwrap_or(u64::MAX);
            // Cap each sleep so a stop raised mid-wait is seen within one poll
            // interval rather than only after the (possibly far) deadline. The
            // cap is below every tick period, so a normal one-tick wait is
            // deliberately split into ~2-5 short sleeps (see PACER_STOP_POLL);
            // each sleeps min(remaining, cap), so the final step is sized to the
            // exact time left and the cap adds no delay of its own.
            let poll_cap = u64::try_from(PACER_STOP_POLL.as_nanos()).unwrap_or(u64::MAX);
            tokio::time::sleep(Duration::from_nanos(nanos.min(poll_cap))).await;
        }
    }
}

/// Deterministic test pacer: a cooperative yield-spin until the (manually
/// advanced) source reaches the deadline — **or `stop` is raised**. **No real
/// sleeps.**
///
/// The test advances the [`ManualTimeSource`] (typically by exactly one tick
/// period before each step), so each `wait_until` returns after at most a couple
/// of cooperative yields — giving a contending consumer task a chance to run
/// while remaining wall-clock-free and flake-free. Checking `stop` each yield is
/// what lets a bounded test (or a real shutdown) end even when the manual clock
/// is frozen on an unreachable deadline — otherwise this spin would never exit.
///
/// [`ManualTimeSource`]: crate::clock::ManualTimeSource
#[derive(Debug, Clone, Copy, Default)]
pub struct CooperativePacer;

impl Pacer for CooperativePacer {
    async fn wait_until(&self, deadline_nanos: i64, source: &dyn TimeSource, stop: &StopSignal) {
        while source.now_nanos() < deadline_nanos {
            if stop.is_stopped() {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
}

/// A cancellation handle for an [`EngineRuntime`].
///
/// Cloneable and `Send`/`Sync`: hand a clone to a controller (or a signal
/// handler) and call [`StopSignal::stop`] to ask the runtime to finish its
/// current tick and return. The runtime checks the flag once per tick, so
/// stopping is prompt and never interrupts a frame mid-composite.
#[derive(Debug, Clone, Default)]
pub struct StopSignal {
    stopped: Arc<AtomicBool>,
}

impl StopSignal {
    /// Create a fresh, not-yet-stopped signal.
    #[must_use]
    pub fn new() -> Self {
        Self {
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Request the runtime to stop after its current tick.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    /// Whether a stop has been requested.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
}

/// What stopped the runtime loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStop {
    /// The [`StopSignal`] was raised.
    Stopped,
    /// The requested fixed tick budget was reached (used by bounded test runs).
    Completed,
    /// The loop handed its timeline to a successor at the agreed cut tick
    /// ([`Handoff`], #311): it emitted every tick below the cut and none at or
    /// above it.
    HandedOff,
}

/// How many ticks ahead of its next tick an outgoing program places the
/// handoff cut. Two ticks give the waiting successor at least one full period
/// to observe the cut and pace to it.
pub const HANDOFF_LEAD_TICKS: u64 = 2;

/// The thread handoff between two programs on the same timeline (#311,
/// ADR-0109 §4): an outgoing program (OLD) and a successor (NEW) built with
/// OLD's seed ([`EngineRuntime::with_seed`]).
///
/// Only OLD's own tick loop chooses the cut: once [`Handoff::request`] is
/// raised, OLD, at its next frame boundary, stores `cut = next + `
/// [`HANDOFF_LEAD_TICKS`] and keeps emitting every tick below `cut`, then
/// returns [`RunStop::HandedOff`] without emitting `cut`. NEW waits (off the
/// emit path) until the cut is known, skips its clock to `cut` and emits from
/// there. Because OLD picks a cut strictly ahead of anything it has emitted
/// and stops exactly below it, and NEW starts exactly at it, no tick index is
/// missed or emitted twice. One atomic state (compare-and-swap transitions); no lock, no await, no channel. A
/// rolled-back request is withdrawn with [`Handoff::retract`].
#[derive(Debug)]
pub struct Handoff {
    /// One atomic state: `HANDOFF_IDLE`, `HANDOFF_REQUESTED`, or the cut tick.
    /// Every transition is a compare-and-swap, so a request, the outgoing
    /// loop's cut choice and a rollback's [`Handoff::retract`] can never race
    /// into an inconsistent state.
    state: AtomicU64,
}

/// No handoff requested.
const HANDOFF_IDLE: u64 = u64::MAX;
/// Requested; the outgoing loop has not chosen a cut yet.
const HANDOFF_REQUESTED: u64 = u64::MAX - 1;

impl Default for Handoff {
    fn default() -> Self {
        Self {
            state: AtomicU64::new(HANDOFF_IDLE),
        }
    }
}

impl Handoff {
    /// A fresh, unrequested handoff.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Ask the outgoing program to hand off at its next frame boundary. A
    /// no-op if already requested or cut.
    pub fn request(&self) {
        let _ = self.state.compare_exchange(
            HANDOFF_IDLE,
            HANDOFF_REQUESTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// Withdraw a request whose cut has not been chosen (a rolled-back
    /// migration): the outgoing program then simply keeps running.
    ///
    /// # Errors
    ///
    /// `Err(cut)` when the outgoing program already chose its cut: the
    /// handoff happened and cannot be withdrawn.
    pub fn retract(&self) -> Result<(), u64> {
        match self.state.compare_exchange(
            HANDOFF_REQUESTED,
            HANDOFF_IDLE,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) | Err(HANDOFF_IDLE) => Ok(()),
            Err(cut) => Err(cut),
        }
    }

    /// The agreed cut tick, once the outgoing program has chosen it.
    #[must_use]
    pub fn cut(&self) -> Option<u64> {
        let state = self.state.load(Ordering::Acquire);
        (state < HANDOFF_REQUESTED).then_some(state)
    }

    /// OLD side, on loop exit: if a handoff is requested and no cut chosen
    /// yet, the cut is `next` (the first tick OLD did not emit).
    fn cut_for_outgoing_at_exit(&self, next: u64) {
        let _ = self.state.compare_exchange(
            HANDOFF_REQUESTED,
            next.min(HANDOFF_REQUESTED - 1),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// OLD side, at a frame boundary: choose the cut if requested and not yet
    /// chosen.
    fn cut_for_outgoing(&self, next: u64) {
        let cut = next
            .saturating_add(HANDOFF_LEAD_TICKS)
            .min(HANDOFF_REQUESTED - 1);
        let _ = self.state.compare_exchange(
            HANDOFF_REQUESTED,
            cut,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// The result of a runtime run: how many ticks were emitted and why it stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunOutcome {
    /// The number of ticks emitted (frames composited + published).
    pub ticks: u64,
    /// Why the loop returned.
    pub stop: RunStop,
}

/// A do-nothing per-tick control hook, used by [`EngineRuntime::run`] /
/// [`EngineRuntime::run_for`] (the paths with no management plane attached).
fn no_control_hook() -> impl FnMut(&mut CompositorDrive<Nv12Image>, Tick) {
    |_drive: &mut CompositorDrive<Nv12Image>, _tick: Tick| {}
}

/// Two-phase frame-boundary control, owned by the output runtime itself.
/// The `after_compose` callback is invoked only after a FRESH successful
/// composition, never for a repeated last-good canvas. No client lock/await.
pub trait FrameControl {
    /// Stage a command against a real tick before composing it.
    fn before_compose(&mut self, drive: &mut CompositorDrive<Nv12Image>, tick: Tick);
    /// Confirm that the staged scene really became a fresh output frame.
    fn after_compose(&mut self, frame: &CompositedFrame);
    /// A catch-up repeat re-emits old pixels; expire holds but do not apply.
    fn on_repeat(&mut self, _drive: &mut CompositorDrive<Nv12Image>, _tick: Tick) {}
    /// The fresh compose of `tick` (staged by [`FrameControl::before_compose`])
    /// failed — a GPU readback deadline miss (issue #395) — and the runtime
    /// re-emitted last-good under `tick` instead (on the very first tick, a
    /// black stand-in, issue #415). A hook that staged a take
    /// must roll it back: the staged scene never reached the output.
    /// `after_compose` is not called for this tick.
    fn on_compose_failed(
        &mut self,
        _drive: &mut CompositorDrive<Nv12Image>,
        _tick: Tick,
        _reason: &str,
    ) {
    }
}

struct LegacyControl<F>(F);
impl<F: FnMut(&mut CompositorDrive<Nv12Image>, Tick)> FrameControl for LegacyControl<F> {
    fn before_compose(&mut self, drive: &mut CompositorDrive<Nv12Image>, tick: Tick) {
        (self.0)(drive, tick);
    }
    fn after_compose(&mut self, _frame: &CompositedFrame) {}
    fn on_repeat(&mut self, drive: &mut CompositorDrive<Nv12Image>, tick: Tick) {
        (self.0)(drive, tick);
    }
}

/// The integrated engine runtime: owns the clock, the drive loop, the outbound
/// isolation publisher, the time source, and the pacer, and runs the per-tick
/// loop (invariant #1).
///
/// The state-snapshot type `S` and event type `E` are whatever the engine wants
/// to surface to control/preview; [`EngineRuntime::run`] derives both from each
/// tick's [`CompositedFrame`] via the supplied projection closures, so the
/// runtime stays agnostic to the wire types while still publishing once per tick.
pub struct EngineRuntime<P> {
    clock: OutputClock,
    drive: CompositorDrive<Nv12Image>,
    #[cfg(test)]
    compose_override: Option<Box<TestCompose>>,
    time_source: Arc<dyn TimeSource>,
    pacer: P,
    /// The seed instant (on the time-source timeline) tick 0 is anchored to.
    seed_nanos: i64,
    /// Cumulative count of ticks emitted across all `run`/`run_for` calls.
    ticks_emitted: Arc<AtomicU64>,
    /// Cumulative count of last-good **repeats** emitted under overload (ADR-T018):
    /// ticks where the loop re-published the held last-good frame (under a fresh,
    /// strictly-increasing pts) instead of composing, to hold wall-clock cadence.
    /// Mirrors `ticks_emitted`; the overload signal for telemetry / the
    /// degradation loop (a rising rate means compose is not fitting the budget).
    frames_repeated: Arc<AtomicU64>,
    /// Cumulative count of fresh ticks whose compose missed its GPU readback
    /// deadline (issue #395) and were re-emitted as last-good instead (each
    /// also counted in `frames_repeated`). Zero on the CPU backend.
    compose_deadline_misses: Arc<AtomicU64>,
    /// Program tick lateness (emit − deadline) at each publish, fresh or
    /// repeat (ADR-0108 §10). Wait-free atomics only.
    lateness: Arc<crate::lateness::TickLateness>,
    /// Where each tick's lateness comes from: wake latency and the compose
    /// phases (#311). Wait-free atomics only.
    phases: Arc<crate::lateness::TickPhases>,
    /// This runtime's outgoing handoff cell: raised by a supervisor to hand
    /// the timeline to a successor (#311). Two atomic loads per tick.
    handoff_out: Arc<Handoff>,
    /// Set on a successor: the predecessor's handoff cell this runtime waits
    /// on before its first tick.
    handoff_in: Option<Arc<Handoff>>,
    /// Never skip a tick, however late (see [`Self::keep_every_tick`]).
    every_tick: bool,
}

#[cfg(test)]
type TestCompose = dyn FnMut(Tick) -> crate::Result<CompositedFrame> + Send;

impl<P: Pacer> EngineRuntime<P> {
    /// Build a runtime. The `seed` is read from `time_source` at construction:
    /// tick `i` is due at `seed + pts_at(i)`.
    #[must_use]
    pub fn new(
        clock: OutputClock,
        drive: CompositorDrive<Nv12Image>,
        time_source: Arc<dyn TimeSource>,
        pacer: P,
    ) -> Self {
        let seed_nanos = time_source.now_nanos();
        Self::with_seed(clock, drive, time_source, pacer, seed_nanos)
    }

    /// Build a runtime anchored to an explicit `seed_nanos` (tick `i` is due at
    /// `seed + pts_at(i)`) instead of "now". This is the migration handoff
    /// (#311): a NEW program built with OLD's seed and a clock skipped to an
    /// upcoming index emits exactly OLD's tick indices, PTS and deadlines, so a
    /// frame-boundary cut from OLD to NEW neither misses nor doubles a tick.
    #[must_use]
    pub fn with_seed(
        clock: OutputClock,
        drive: CompositorDrive<Nv12Image>,
        time_source: Arc<dyn TimeSource>,
        pacer: P,
        seed_nanos: i64,
    ) -> Self {
        Self {
            clock,
            drive,
            #[cfg(test)]
            compose_override: None,
            time_source,
            pacer,
            seed_nanos,
            ticks_emitted: Arc::new(AtomicU64::new(0)),
            frames_repeated: Arc::new(AtomicU64::new(0)),
            compose_deadline_misses: Arc::new(AtomicU64::new(0)),
            lateness: crate::lateness::TickLateness::shared(),
            phases: crate::lateness::TickPhases::shared(),
            handoff_out: Handoff::shared(),
            handoff_in: None,
            every_tick: false,
        }
    }

    /// Emit every tick, however far behind the wall clock (ADR-T018, #1118).
    ///
    /// For a bounded run that waits for its encoder: nobody watches it live, so
    /// being late costs nothing and a missing tick is a fault. Such a run never
    /// jumps to the present, and composes a new picture after at most
    /// [`MAX_REPEATS_BETWEEN_CONTROL`] repeats, so its picture does not freeze.
    /// Never for a live output, which has to be on time.
    pub fn keep_every_tick(&mut self) {
        self.every_tick = true;
    }

    /// The fixed output cadence of the underlying clock.
    #[must_use]
    pub fn cadence(&self) -> multiview_core::time::Rational {
        self.clock.cadence()
    }

    /// The seed instant (time-source nanoseconds) tick 0 is anchored to.
    #[must_use]
    pub const fn seed_nanos(&self) -> i64 {
        self.seed_nanos
    }

    /// The absolute deadline (time-source nanoseconds) of the next tick to emit.
    #[must_use]
    pub fn next_deadline_nanos(&self) -> i64 {
        self.clock
            .deadline_nanos(self.clock.next_index(), self.seed_nanos)
    }

    /// Total ticks emitted by this runtime so far.
    #[must_use]
    pub fn ticks_emitted(&self) -> u64 {
        self.ticks_emitted.load(Ordering::Acquire)
    }

    /// A clone of the wait-free cumulative-ticks counter.
    ///
    /// The runtime increments this every tick (`fetch_add`, Release). A holder of
    /// the clone reads it Acquire from **another task/thread** without locking or
    /// blocking the tick loop — exactly what MP-1's [`ProgramSet`](crate::ProgramSet)
    /// supervisor samples to prove a sibling program's clock keeps advancing while
    /// this one runs on its own task (invariants #1 + #10, per program).
    #[must_use]
    pub fn ticks_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.ticks_emitted)
    }

    /// Total last-good **repeats** emitted under overload so far (ADR-T018).
    ///
    /// Zero whenever compose keeps up with the tick budget; a rising value is the
    /// engine telling you the host is contended and the output is **holding
    /// cadence by repeating rather than slipping**. Read wait-free from any thread.
    #[must_use]
    pub fn frames_repeated(&self) -> u64 {
        self.frames_repeated.load(Ordering::Acquire)
    }

    /// A clone of the wait-free cumulative-repeats counter, for an off-thread
    /// telemetry/degradation sampler (mirrors [`EngineRuntime::ticks_counter`]).
    #[must_use]
    pub fn frames_repeated_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.frames_repeated)
    }

    /// Total fresh ticks whose compose missed its GPU readback deadline and
    /// were re-emitted as last-good (issue #395). Read wait-free.
    #[must_use]
    pub fn compose_deadline_misses(&self) -> u64 {
        self.compose_deadline_misses.load(Ordering::Acquire)
    }

    /// A clone of the wait-free compose-deadline-miss counter, for an
    /// off-thread telemetry sampler (mirrors
    /// [`EngineRuntime::frames_repeated_counter`]).
    #[must_use]
    pub fn compose_deadline_misses_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.compose_deadline_misses)
    }

    /// The shared Program tick-lateness histogram (read off-thread).
    #[must_use]
    pub fn lateness(&self) -> Arc<crate::lateness::TickLateness> {
        Arc::clone(&self.lateness)
    }

    /// The shared per-tick phase histograms (wake latency, compose phases;
    /// read off-thread).
    #[must_use]
    pub fn phases(&self) -> Arc<crate::lateness::TickPhases> {
        Arc::clone(&self.phases)
    }

    /// This runtime's outgoing handoff cell (raise [`Handoff::request`] on it
    /// to hand the timeline to a successor waiting on the same cell).
    #[must_use]
    pub fn handoff(&self) -> Arc<Handoff> {
        Arc::clone(&self.handoff_out)
    }

    /// Make this runtime the successor of the program owning `predecessor`:
    /// its first run waits for the predecessor's cut and starts exactly there.
    /// Build it with the predecessor's seed ([`EngineRuntime::with_seed`]).
    pub fn succeed(&mut self, predecessor: Arc<Handoff>) {
        self.handoff_in = Some(predecessor);
    }

    /// Record the lateness of the tick just published (one time-source read
    /// plus atomics; never allocates or locks).
    fn record_lateness(&self, tick_index: u64) -> i64 {
        let deadline = self.clock.deadline_nanos(tick_index, self.seed_nanos);
        let now = self.time_source.now_nanos();
        self.lateness.record(now, deadline);
        now
    }

    /// Run the tick loop **forever**, until `stop` is raised.
    ///
    /// Per tick: pace to the wall-clock deadline (via the pacer + time source),
    /// advance the clock, compose exactly one frame, and publish a derived state
    /// snapshot + event through the (non-blocking) `publisher`. Never awaits an
    /// input or a consumer.
    ///
    /// `state_of` projects each tick's [`CompositedFrame`] into the wire state
    /// type `S`, published to the wait-free latest slot every tick. `event_of`
    /// projects it into an *optional* event `E`: it is published to the
    /// drop-oldest broadcast only when it returns `Some`, so events stay sparse
    /// (state-change driven), never one-per-tick. Both run on the hot loop, so
    /// keep them cheap and panic-free.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::Canvas`] only if the compositor rejects the
    /// (structurally fixed) canvas geometry — input health is never an error.
    pub async fn run<S, E, FS, FE>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        mut state_of: FS,
        mut event_of: FE,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
    {
        let mut no_control = no_control_hook();
        self.run_inner(
            publisher,
            stop,
            None,
            &mut state_of,
            &mut event_of,
            &mut LegacyControl(&mut no_control),
        )
        .await
    }

    /// Run the tick loop for at most `max_ticks` ticks (or until `stop`), for
    /// bounded soak/integration tests. Otherwise identical to [`EngineRuntime::run`].
    ///
    /// # Errors
    ///
    /// See [`EngineRuntime::run`].
    pub async fn run_for<S, E, FS, FE>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        max_ticks: u64,
        mut state_of: FS,
        mut event_of: FE,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
    {
        let mut no_control = no_control_hook();
        self.run_inner(
            publisher,
            stop,
            Some(max_ticks),
            &mut state_of,
            &mut event_of,
            &mut LegacyControl(&mut no_control),
        )
        .await
    }

    /// Run **forever** (until `stop`) while applying control-plane
    /// reconfiguration at each frame boundary via `control`.
    ///
    /// `control` is invoked once per tick, between the clock advance and the
    /// compose, with `&mut` access to the [`CompositorDrive`] — the seam through
    /// which the management plane drains its non-blocking command queue and
    /// applies hot swaps ([`CompositorDrive::set_layout`] /
    /// [`CompositorDrive::insert_store`]). It **must not block, await, or hold a
    /// client-fillable lock**: it runs on the output-clock loop, so a stall there
    /// would falter program output (invariants #1 + #10). Otherwise identical to
    /// [`EngineRuntime::run`].
    ///
    /// # Errors
    ///
    /// See [`EngineRuntime::run`].
    pub async fn run_with_control<S, E, FS, FE, FC>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        mut state_of: FS,
        mut event_of: FE,
        mut control: FC,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
        FC: FnMut(&mut CompositorDrive<Nv12Image>),
    {
        self.run_with_tick_control(
            publisher,
            stop,
            &mut state_of,
            &mut event_of,
            |drive, _tick| {
                control(drive);
            },
        )
        .await
    }

    /// Run with a frame-boundary hook that receives the exact output tick.
    /// The hook must remain synchronous, bounded and independent of consumers.
    ///
    /// # Errors
    ///
    /// See [`EngineRuntime::run`].
    pub async fn run_with_tick_control<S, E, FS, FE, FC>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        mut state_of: FS,
        mut event_of: FE,
        mut control: FC,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
        FC: FnMut(&mut CompositorDrive<Nv12Image>, Tick),
    {
        self.run_with_frame_control(
            publisher,
            stop,
            &mut state_of,
            &mut event_of,
            LegacyControl(&mut control),
        )
        .await
    }

    /// A two-phase owned hook that only acknowledges a command AFTER a real
    /// frame has been composited (never on a repeated last-good tick).
    ///
    /// # Errors
    /// Propagates compositor errors without a false applied receipt.
    pub async fn run_with_frame_control<S, E, FS, FE, FC>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        mut state_of: FS,
        mut event_of: FE,
        mut control: FC,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
        FC: FrameControl,
    {
        self.run_inner(
            publisher,
            stop,
            None,
            &mut state_of,
            &mut event_of,
            &mut control,
        )
        .await
    }

    /// Bounded (`max_ticks`) counterpart of [`EngineRuntime::run_with_control`],
    /// for deterministic integration tests of the control seam.
    ///
    /// # Errors
    ///
    /// See [`EngineRuntime::run`].
    pub async fn run_for_with_control<S, E, FS, FE, FC>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        max_ticks: u64,
        mut state_of: FS,
        mut event_of: FE,
        mut control: FC,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
        FC: FnMut(&mut CompositorDrive<Nv12Image>),
    {
        self.run_for_with_tick_control(
            publisher,
            stop,
            max_ticks,
            &mut state_of,
            &mut event_of,
            |drive, _tick| control(drive),
        )
        .await
    }

    /// Bounded counterpart of [`EngineRuntime::run_with_tick_control`].
    ///
    /// # Errors
    ///
    /// See [`EngineRuntime::run`].
    pub async fn run_for_with_tick_control<S, E, FS, FE, FC>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        max_ticks: u64,
        mut state_of: FS,
        mut event_of: FE,
        mut control: FC,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
        FC: FnMut(&mut CompositorDrive<Nv12Image>, Tick),
    {
        self.run_for_with_frame_control(
            publisher,
            stop,
            max_ticks,
            &mut state_of,
            &mut event_of,
            LegacyControl(&mut control),
        )
        .await
    }

    /// Bounded two-phase frame-control path for deterministic cadence tests.
    ///
    /// # Errors
    /// Propagates compositor errors without acknowledging a failed image.
    pub async fn run_for_with_frame_control<S, E, FS, FE, FC>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        max_ticks: u64,
        mut state_of: FS,
        mut event_of: FE,
        mut control: FC,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
        FC: FrameControl,
    {
        self.run_inner(
            publisher,
            stop,
            Some(max_ticks),
            &mut state_of,
            &mut event_of,
            &mut control,
        )
        .await
    }

    /// Whether the next tick belongs to a successor (a handoff cut was chosen
    /// and the clock reached it). Two atomic loads.
    fn at_or_past_cut(&self) -> bool {
        self.handoff_out
            .cut()
            .is_some_and(|cut| self.clock.next_index() >= cut)
    }

    async fn run_inner<S, E, FS, FE, FC>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        max_ticks: Option<u64>,
        state_of: &mut FS,
        event_of: &mut FE,
        control: &mut FC,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
        FC: FrameControl,
    {
        let outcome = self
            .run_loop(publisher, stop, max_ticks, state_of, event_of, control)
            .await;
        // However the loop ended (stop, budget, error), a requested handoff
        // always gets a cut: the next tick this runtime has not emitted. A
        // successor waiting on it then starts exactly there instead of waiting
        // forever for a predecessor that is gone (#311).
        self.handoff_out
            .cut_for_outgoing_at_exit(self.clock.next_index());
        outcome
    }

    #[allow(clippy::too_many_lines)]
    // reason: the protected tick loop reads top to bottom as one unit (pace,
    // cadence-hold repeats, compose, publish) with its handoff and stop exits
    // inline; splitting it would scatter the invariant-#1 reasoning.
    async fn run_loop<S, E, FS, FE, FC>(
        &mut self,
        publisher: &EnginePublisher<S, E>,
        stop: &StopSignal,
        max_ticks: Option<u64>,
        state_of: &mut FS,
        event_of: &mut FE,
        control: &mut FC,
    ) -> crate::Result<RunOutcome>
    where
        FS: FnMut(&CompositedFrame) -> S,
        FE: FnMut(&CompositedFrame) -> Option<E>,
        FC: FrameControl,
    {
        let mut emitted: u64 = 0;
        // The last fresh composite, held so the loop can re-emit it (under a fresh
        // pts) for any tick whose wall-clock deadline already passed while a slow
        // compose ran — holding 1.0× cadence instead of slipping (ADR-T018, inv
        // #1/#2/#3). `None` only before the very first frame is composed.
        let mut last_good: Option<CompositedFrame> = None;
        // Repeats emitted since the control hook last ran (#143). Reset on every
        // hook call; the repeat path runs the hook once this reaches
        // `MAX_REPEATS_BETWEEN_CONTROL`, so command drain can never be starved by
        // a catch-up burst however slow a per-tick stage is.
        let mut repeats_since_control: u32 = 0;
        // Successor side of a handoff (#311): wait, off the emit path, until
        // the predecessor has chosen its cut, then start exactly at the cut.
        if !self.await_predecessor_cut(stop).await {
            return Ok(RunOutcome {
                ticks: 0,
                stop: RunStop::Stopped,
            });
        }
        loop {
            if stop.is_stopped() {
                return Ok(RunOutcome {
                    ticks: emitted,
                    stop: RunStop::Stopped,
                });
            }
            if let Some(max) = max_ticks {
                if emitted >= max {
                    return Ok(RunOutcome {
                        ticks: emitted,
                        stop: RunStop::Completed,
                    });
                }
            }

            // Outgoing side of a handoff (#311): choose the cut once requested,
            // and never emit the cut or any later tick.
            self.handoff_out.cut_for_outgoing(self.clock.next_index());
            if self.at_or_past_cut() {
                return Ok(RunOutcome {
                    ticks: emitted,
                    stop: RunStop::HandedOff,
                });
            }

            // 1. Pace to the due tick's absolute deadline (the only `.await` that
            //    gates the loop — and it gates only on the clock or a raised stop,
            //    never on an input or a consumer).
            let index = self.clock.next_index();
            let deadline = self.clock.deadline_nanos(index, self.seed_nanos);
            self.pacer
                .wait_until(deadline, self.time_source.as_ref(), stop)
                .await;
            // The pacer returns early on stop (so it cannot spin/sleep forever on an
            // unreachable deadline). Re-check here and return WITHOUT composing this
            // tick, so a stop raised mid-wait ends the loop within one poll interval
            // rather than emitting one more frame past the deadline it never met.
            if stop.is_stopped() {
                return Ok(RunOutcome {
                    ticks: emitted,
                    stop: RunStop::Stopped,
                });
            }
            // Wake lateness (#311): the instant the wait returned, recorded
            // below against the deadline of the tick that is composed fresh
            // (after any cadence-hold repeats), so a fresh tick's emit
            // lateness is its wake plus its compose. One time read.
            let t_wake = self.time_source.now_nanos();

            // 1.5 DROP/REPEAT-TO-CADENCE (ADR-T018). If compose has fallen behind
            //     wall-clock (a CPU/GPU-contended host), re-emit the held last-good
            //     frame for each whole tick-period that has ALREADY elapsed, each
            //     under a fresh strictly-increasing pts — so the emitted tick tracks
            //     wall-clock at 1.0× rather than the loop free-running at compose
            //     speed and slipping (the frigate 84-minute-lag failure). Off the
            //     overload path the predicate below is false on the first check and
            //     this is a no-op — byte-identical to composing one fresh frame per
            //     tick. Entered only once a last-good frame exists (the first tick
            //     always composes fresh, never repeats an absent frame).
            if last_good.is_some() {
                let mut repeats: u32 = 0;
                loop {
                    if stop.is_stopped() {
                        return Ok(RunOutcome {
                            ticks: emitted,
                            stop: RunStop::Stopped,
                        });
                    }
                    if let Some(max) = max_ticks {
                        if emitted >= max {
                            return Ok(RunOutcome {
                                ticks: emitted,
                                stop: RunStop::Completed,
                            });
                        }
                    }
                    let next = self.clock.next_index();
                    if self.at_or_past_cut() {
                        return Ok(RunOutcome {
                            ticks: emitted,
                            stop: RunStop::HandedOff,
                        });
                    }
                    let now = self.time_source.now_nanos();
                    // `next` is the freshest due tick exactly when the tick AFTER it
                    // is not yet due. Gate strictly on the exact deadline (never a
                    // rounded wall-index): on a healthy sub-period-late wake this is
                    // true immediately, so we compose `next` fresh below rather than
                    // composing it ahead of its deadline (the floor-not-nearest fix).
                    if now
                        < self
                            .clock
                            .deadline_nanos(next.saturating_add(1), self.seed_nanos)
                    {
                        break;
                    }
                    if self.every_tick && repeats >= MAX_REPEATS_BETWEEN_CONTROL {
                        break;
                    }
                    if repeats >= MAX_REPEATS_PER_TICK {
                        // Pathological one-off jump (a multi-second deschedule / VM
                        // pause where CLOCK_MONOTONIC leaps): stop emitting a per-frame
                        // burst and resync the counter to the wall-clock FLOOR tick in
                        // ONE `skip_to`, accepting one bounded discontinuity rather than
                        // unbounded catch-up. `cap_resync_floor` is O(1) and never
                        // composes a tick before its deadline (inv #1) — see its docs.
                        // Never resync past a handoff cut: the successor owns
                        // every tick from the cut on (#311).
                        let floor = self.cap_resync_floor(now, next);
                        let floor = self.handoff_out.cut().map_or(floor, |cut| floor.min(cut));
                        self.clock.skip_to(floor);
                        break;
                    }
                    // Re-emit last-good under the fresh tick: the held canvas is
                    // reused IN PLACE (only the tick/pts changes), so a repeat is not
                    // a multi-MB plane copy on the hot loop — the downstream
                    // `state_of` fan-out clones the canvas once, exactly as it does
                    // for a fresh frame (inv #3: a repeat carries a NEW pts, never a
                    // duplicate/rewound one).
                    // Bounded control cadence (#143, inv #1/#10): a long burst
                    // still drains the command queue every
                    // `MAX_REPEATS_BETWEEN_CONTROL` repeats. The hook is the same
                    // non-blocking O(1) frame-boundary seam as the fresh path; a
                    // swap it applies lands on the next fresh compose.
                    // The repeat tick is drawn first so the tick-aware hook
                    // (switcher transition timing, SW-3) sees the exact tick
                    // being emitted, never a stale or future one.
                    let repeat_tick: Tick = self.clock.tick();
                    if repeats_since_control >= MAX_REPEATS_BETWEEN_CONTROL {
                        control.on_repeat(&mut self.drive, repeat_tick);
                        repeats_since_control = 0;
                    }
                    let Some(last) = last_good.as_mut() else {
                        break;
                    };
                    last.tick = repeat_tick;
                    // Mark the repeat so a projection can skip its expensive
                    // per-frame stages (probes) and reuse its last result: the
                    // canvas is unchanged, and paying full cost per catch-up tick
                    // is what kept the burst from ever catching up (#143).
                    last.repeat = true;
                    publisher.publish_state(state_of(&*last));
                    if let Some(event) = event_of(&*last) {
                        publisher.publish_event(event);
                    }
                    self.record_lateness(repeat_tick.index);
                    emitted = emitted.saturating_add(1);
                    self.ticks_emitted.fetch_add(1, Ordering::AcqRel);
                    self.frames_repeated.fetch_add(1, Ordering::AcqRel);
                    repeats = repeats.saturating_add(1);
                    repeats_since_control = repeats_since_control.saturating_add(1);
                }
            }

            // A catch-up resync (`skip_to`) may have jumped past a handoff cut:
            // the successor owns every tick from the cut on.
            if self.at_or_past_cut() {
                return Ok(RunOutcome {
                    ticks: emitted,
                    stop: RunStop::HandedOff,
                });
            }

            // 2. Advance the clock for the fresh tick (pure `out_pts = f(tick)`).
            let tick: Tick = self.clock.tick();

            // 2.5 Apply any pending control-plane reconfiguration AT THE FRAME
            //     BOUNDARY (between ticks), before composing this tick — so a
            //     hot layout/source swap takes effect on the very frame it lands.
            //     The hook MUST be non-blocking and allocation-light (it drains a
            //     non-blocking queue and applies O(1) `set_layout`/`insert_store`);
            //     it never awaits and never holds a lock a client can fill, so the
            //     output clock cannot be stalled by control (invariants #1 + #10).
            //     Each phase boundary below is one time-source read feeding the
            //     wait-free phase histograms (#311), so the cost of a tick is
            //     attributable without a profiler.
            self.phases.wake.record(
                t_wake,
                self.clock.deadline_nanos(tick.index, self.seed_nanos),
            );
            let t_hook = self.time_source.now_nanos();
            control.before_compose(&mut self.drive, tick);
            repeats_since_control = 0;
            let t_composite = self.time_source.now_nanos();

            // 3. Sample + compose exactly one frame (lock-free, never blocks on
            //    an input; a GPU readback wait is bounded, issue #395).
            #[cfg(not(test))]
            let composed = self.drive.compose(tick);
            #[cfg(test)]
            let composed = match self.compose_override.as_mut() {
                Some(compose) => compose(tick),
                None => self.drive.compose(tick),
            };
            let frame = match composed {
                Ok(frame) => frame,
                Err(crate::Error::ComposeDeadline(reason)) => {
                    // The GPU missed this tick's readback deadline: never end
                    // the run and never slip — the tick is still emitted.
                    if let Some(last) = last_good.as_mut() {
                        self.compose_deadline_misses.fetch_add(1, Ordering::AcqRel);
                        // The staged scene never reaches the output: let the
                        // hook roll a staged take back.
                        control.on_compose_failed(&mut self.drive, tick, &reason);
                        // Re-emit last-good under THIS tick, exactly like the
                        // cadence-hold repeat path (fresh pts, counted).
                        last.tick = tick;
                        last.repeat = true;
                        publisher.publish_state(state_of(&*last));
                        if let Some(event) = event_of(&*last) {
                            publisher.publish_event(event);
                        }
                        self.record_lateness(tick.index);
                        emitted = emitted.saturating_add(1);
                        self.ticks_emitted.fetch_add(1, Ordering::AcqRel);
                        self.frames_repeated.fetch_add(1, Ordering::AcqRel);
                        continue;
                    }
                    // The very first tick has nothing to repeat: emit a black
                    // stand-in at canvas size (a memset, never a composite,
                    // so this tick is bounded like every other, issue #415).
                    // It is counted as a miss, the staged scene is rolled
                    // back, and it becomes last-good until the GPU (or its
                    // CPU fallback) delivers.
                    self.compose_deadline_misses.fetch_add(1, Ordering::AcqRel);
                    control.on_compose_failed(&mut self.drive, tick, &reason);
                    let placeholder = self.drive.placeholder_frame(tick)?;
                    publisher.publish_state(state_of(&placeholder));
                    if let Some(event) = event_of(&placeholder) {
                        publisher.publish_event(event);
                    }
                    self.record_lateness(tick.index);
                    emitted = emitted.saturating_add(1);
                    self.ticks_emitted.fetch_add(1, Ordering::AcqRel);
                    self.frames_repeated.fetch_add(1, Ordering::AcqRel);
                    last_good = Some(placeholder);
                    continue;
                }
                Err(other) => return Err(other),
            };
            let t_after = self.time_source.now_nanos();
            control.after_compose(&frame);
            let t_project = self.time_source.now_nanos();

            // 4. Publish outward — wait-free state slot + non-blocking drop-oldest
            //    event stream. Neither can be back-pressured by a consumer.
            publisher.publish_state(state_of(&frame));
            let t_published = self.record_lateness(tick.index);
            self.phases.hook.record(t_composite, t_hook);
            self.phases.composite.record(t_after, t_composite);
            self.phases.after.record(t_project, t_after);
            self.phases.project.record(t_published, t_project);
            self.phases.compose.record(t_published, t_hook);
            // Events are sparse: publish only when the projection yields one, so
            // the drop-oldest broadcast carries state changes, not a per-tick
            // flood. The state slot above still refreshes every tick.
            if let Some(event) = event_of(&frame) {
                publisher.publish_event(event);
            }

            // Hold this fresh composite as last-good for the cadence-hold repeat
            // path above (cheap: the frame moves in; the canvas pixels are not
            // copied here).
            last_good = Some(frame);

            emitted = emitted.saturating_add(1);
            self.ticks_emitted.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Successor side of a handoff: if this runtime succeeds a predecessor,
    /// wait (pacer-paced, stop-aware, never on the emit path) until the
    /// predecessor has chosen its cut, then skip the clock to it. Returns
    /// `false` if `stop` was raised first.
    async fn await_predecessor_cut(&mut self, stop: &StopSignal) -> bool {
        let Some(predecessor) = self.handoff_in.take() else {
            return true;
        };
        let poll = i64::try_from(HANDOFF_POLL.as_nanos()).unwrap_or(i64::MAX);
        loop {
            if stop.is_stopped() {
                return false;
            }
            if let Some(cut) = predecessor.cut() {
                self.clock.skip_to(cut);
                return true;
            }
            let until = self.time_source.now_nanos().saturating_add(poll);
            self.pacer
                .wait_until(until, self.time_source.as_ref(), stop)
                .await;
        }
    }

    /// The wall-clock **floor tick** for the cadence-hold cap path: the greatest
    /// index whose deadline has already passed (`deadline_nanos(idx) <= now`),
    /// clamped to `>= next`. Used after `MAX_REPEATS_PER_TICK` last-good repeats to
    /// resync the counter to wall-clock in one `skip_to` (ADR-T018), dropping the
    /// skipped ticks rather than grinding them out frame-by-frame.
    ///
    /// **O(1) and provably bounded** on the output-clock hot path — no loop whose
    /// length would depend on the cadence.
    ///
    /// The estimate is the floor against the **exact rational** period — a tick
    /// spans `den/num` seconds, so `floor(elapsed_ns / period) =
    /// elapsed_ns · num / (NANOS_PER_SEC · den)` in i128 (no overflow, no period
    /// rounding, no `/0`: the divisor is `den`, never `pts_at(1)`). Dividing by the
    /// *rounded* `pts_at(1)` would diverge from the true floor without bound as the
    /// index grows on a non-integer cadence (`idx·round(period)` vs `round(idx·period)`),
    /// so a fixed correction could not recover it and the resync would collapse to
    /// `next` — grinding the backlog. The exact-rational form has no such drift.
    ///
    /// The clock's actual `deadline_nanos(idx) = seed + pts_at(idx)` rounds `pts_at`
    /// to the nearest ns, so the floor against the *rounded* deadlines is the exact
    /// floor ±1. One O(1) up-step and one O(1) down-step (mutually exclusive)
    /// reconcile that boundary against the real `deadline_nanos`. **The ±1 step is
    /// provably sufficient** because the exact per-tick period is `>= 1 ns`: both
    /// `Canvas::validate` and `OutputClock::new` reject a cadence with a
    /// sub-nanosecond period (`fps > 1 GHz`, see `Rational::has_subnanosecond_period`),
    /// so consecutive ticks have strictly increasing rounded deadlines and the rounded
    /// floor cannot diverge from the exact floor by more than one. The result is
    /// always `>= next + 1` with `deadline_nanos(result) <= now` — it never composes
    /// a tick ahead of its deadline (inv #1) — because the caller only enters the cap
    /// path after the break predicate failed (`now >= deadline_nanos(next + 1)`), so
    /// the true floor is `>= next + 1`.
    fn cap_resync_floor(&self, now: i64, next: u64) -> u64 {
        let cadence = self.clock.cadence();
        if cadence.num <= 0 || cadence.den <= 0 {
            // Degenerate cadence (rejected by `OutputClock::new`): no skip.
            return next;
        }
        let elapsed = i128::from(now.saturating_sub(self.seed_nanos).max(0));
        let denom = 1_000_000_000_i128.saturating_mul(i128::from(cadence.den));
        let est = elapsed.saturating_mul(i128::from(cadence.num)) / denom;
        let mut floor_idx = u64::try_from(est).unwrap_or(0).max(next);
        if self
            .clock
            .deadline_nanos(floor_idx.saturating_add(1), self.seed_nanos)
            <= now
        {
            // Up-step: the next tick's (rounded) deadline has also passed.
            floor_idx = floor_idx.saturating_add(1);
        } else if floor_idx > next && self.clock.deadline_nanos(floor_idx, self.seed_nanos) > now {
            // Down-step: this tick's (rounded) deadline is still in the future.
            floor_idx = floor_idx.saturating_sub(1);
        }
        floor_idx
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::clock::ManualTimeSource;
    use crate::{aux_tick_channel, ClosureControl, WithAuxTick};
    use multiview_compositor::blend::LinearRgba;
    use multiview_compositor::pipeline::CanvasColor;
    use multiview_core::layout::{Canvas, Layout};
    use multiview_core::time::Rational;

    /// #1156: even when Program misses a picture, aux gets that tick before
    /// compose starts. Exercise both the first-tick stand-in and later repeats.
    #[tokio::test]
    async fn aux_gets_every_tick_before_program_misses_its_compose_deadline() {
        const RUN: u64 = 45;
        let cadence = Rational::FPS_29_97;
        let color = CanvasColor::default();
        let drive = CompositorDrive::new(
            Arc::new(Layout {
                name: "aux-deadline-test".to_owned(),
                canvas: Canvas {
                    width: 16,
                    height: 16,
                    fps_num: cadence.num,
                    fps_den: cadence.den,
                },
                cells: Vec::new(),
            }),
            std::collections::HashMap::new(),
            Nv12Image::solid(16, 16, 16, 128, 128, color.output_tag()).unwrap(),
            color,
            LinearRgba::TRANSPARENT,
        )
        .unwrap();
        let time = Arc::new(ManualTimeSource::new());
        let mut runtime = EngineRuntime::new(
            OutputClock::new(cadence).unwrap(),
            drive,
            time.clone(),
            CooperativePacer,
        );
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        let (sent, dropped) = (tx.sent_counter(), tx.dropped_counter());
        let aux_clock = OutputClock::new(cadence).unwrap();
        let mut next = 0;
        runtime.compose_override = Some(Box::new(move |tick| {
            // No receiver thread or wait: the offer must already be queued
            // when we enter the compose call, including on tick zero.
            let aux = rx.try_recv().expect("aux offer must precede compose");
            assert_eq!((aux.index, aux.pts), (next, aux_clock.pts_at(next)));
            assert_eq!((tick.index, tick.pts), (aux.index, aux.pts));
            next += 1;
            time.set(aux_clock.deadline_nanos(next, 0));
            Err(crate::Error::ComposeDeadline("scripted miss".to_owned()))
        }));

        let publisher = EnginePublisher::new(64);
        let mut subscription = publisher.subscribe();
        let outcome = runtime
            .run_for_with_frame_control(
                &publisher,
                &StopSignal::new(),
                RUN,
                |frame| frame.tick.index,
                |frame| Some((frame.tick.index, frame.tick.pts, frame.repeat)),
                WithAuxTick {
                    inner: ClosureControl(|_: &mut CompositorDrive<Nv12Image>| {}),
                    aux: tx,
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome.stop, RunStop::Completed);
        assert_eq!(outcome.ticks, RUN);
        assert_eq!(runtime.compose_deadline_misses(), RUN);
        assert_eq!(runtime.frames_repeated(), RUN);
        assert_eq!(sent.load(Ordering::Relaxed), RUN);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        let program_clock = OutputClock::new(cadence).unwrap();
        for index in 0..RUN {
            let published = subscription.try_recv().unwrap();
            assert_eq!(published.seq, index + 1);
            assert_eq!(*published.event, (index, program_clock.pts_at(index), true));
        }
        assert!(subscription.is_empty());
    }
}
