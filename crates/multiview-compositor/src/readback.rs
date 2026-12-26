//! The **bounded GPU readback** state machine (issue #395, ADR-0109 §9).
//!
//! The GPU compositor composites synchronously on the output-clock thread:
//! submit, then wait for the NV12 planes to map back to the host. A hung or slow
//! GPU must never stall Program (invariant #1), so the wait is **bounded**:
//!
//! * **One bounded wait per frame, measured from submit.** [`ReadbackGate::wait`]
//!   polls the in-flight readback until it is ready or [`ReadbackGate::deadline`]
//!   has elapsed since submit. A miss returns [`Error::GpuDeadline`] — the
//!   engine then repeats last-good under this tick (counted), it does not
//!   re-composite on the CPU (the budget is already spent).
//! * **Fail fast while stalled.** The missed readback is kept in a stall slot
//!   (its buffers are mid-map and must not be reused). Every later frame first
//!   calls [`ReadbackGate::admit`], a non-blocking check: while the readback is
//!   outstanding for less than [`STALL_HOLD`] it returns
//!   [`Error::GpuDeadline`] at once (no wait, no GPU work); after
//!   [`STALL_HOLD`] it returns [`Error::GpuRuntime`] so the run backend
//!   composites the frame on the CPU reference (the picture keeps moving on a
//!   GPU that never answers).
//! * **Automatic recovery.** Once the stalled readback completes (or fails), it
//!   is released and the frame composes on the GPU again.
//!
//! The machine is backend-independent ([`PendingReadback`]) so it is tested
//! GPU-free: the wgpu compositor plugs in its buffer maps, and the
//! [`SimulatedGpu`] chaos seam plugs in a fake device whose readback completes
//! `latency` after submit, or never while hung.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::blend::LinearRgba;
use crate::error::{Error, Result};
use crate::pipeline::{CanvasColor, Nv12Image, Tile};

/// The largest readback wait one frame may spend (10 ms).
///
/// The measured 1080p GPU round trip on the reference server is about 4 ms
/// (ADR-0109 §8), so 10 ms is 2.5× healthy headroom while staying well inside
/// a 25–30 fps period. Shorter periods use half the period instead
/// ([`readback_deadline`]).
pub const MAX_READBACK_DEADLINE: Duration = Duration::from_millis(10);

/// The readback deadline of a compositor whose output frame period was never
/// set (2 s): an off-clock caller (a test, a one-shot render) still never waits
/// forever, but a cold pipeline or a software rasteriser is not held to the
/// output-clock budget. The engine always sets the period
/// ([`ReadbackGate::set_frame_period`]) before the clock composes, so Program
/// runs under [`readback_deadline`], never this.
pub const UNCLOCKED_READBACK_DEADLINE: Duration = Duration::from_secs(2);

/// How long a stalled readback makes frames fail fast (repeat last-good)
/// before the run backend starts compositing them on the CPU reference
/// (500 ms: long enough to ride out a transient driver hiccup without paying
/// the CPU composite, short enough that a dead GPU freezes the picture for at
/// most half a second).
pub const STALL_HOLD: Duration = Duration::from_millis(500);

/// The readback deadline for an output `period`: `min(10 ms, period / 2)`.
///
/// Half a period leaves the other half for wake + hook + upload + submit +
/// project. This bounds only the readback wait; the rest of the tick is not
/// bounded by it (ADR-0109 §9). A zero (unknown) period yields
/// [`MAX_READBACK_DEADLINE`].
#[must_use]
pub fn readback_deadline(period: Duration) -> Duration {
    if period.is_zero() {
        return MAX_READBACK_DEADLINE;
    }
    MAX_READBACK_DEADLINE.min(period / 2)
}

/// One poll of an in-flight readback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadbackPoll {
    /// Every plane is mapped and can be read.
    Ready,
    /// Still in flight.
    Pending,
    /// The readback failed (a map error, a closed callback channel, or a
    /// non-timeout device poll error).
    Failed(String),
}

/// An in-flight GPU readback the [`ReadbackGate`] can poll.
pub trait PendingReadback {
    /// Drive the device and report the readback state. `wait` bounds how long
    /// this call may block (`None` or zero: do not block at all).
    fn poll(&mut self, wait: Option<Duration>) -> ReadbackPoll;
    /// Whether any part of the readback is still outstanding (a buffer whose
    /// map has not resolved yet must not be reused).
    fn outstanding(&self) -> bool;
    /// Release what is mapped (unmap), discarding the data.
    fn release(&mut self);
}

/// A missed readback held until it resolves.
#[derive(Debug)]
struct Stall<P> {
    pending: P,
    since: Instant,
}

/// The per-compositor stall/deadline state machine (see the module docs).
#[derive(Debug)]
pub struct ReadbackGate<P> {
    deadline_nanos: AtomicU64,
    stall_hold: Duration,
    stall: Mutex<Option<Stall<P>>>,
    misses: AtomicU64,
    stalls: AtomicU64,
}

impl<P> Default for ReadbackGate<P> {
    fn default() -> Self {
        Self::new(UNCLOCKED_READBACK_DEADLINE, STALL_HOLD)
    }
}

/// `Duration` → saturating `u64` nanoseconds.
fn nanos_u64(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

impl<P> ReadbackGate<P> {
    /// A gate with an explicit `deadline` and `stall_hold`.
    #[must_use]
    pub fn new(deadline: Duration, stall_hold: Duration) -> Self {
        Self {
            deadline_nanos: AtomicU64::new(nanos_u64(deadline)),
            stall_hold,
            stall: Mutex::new(None),
            misses: AtomicU64::new(0),
            stalls: AtomicU64::new(0),
        }
    }

    /// The current per-frame readback deadline.
    #[must_use]
    pub fn deadline(&self) -> Duration {
        Duration::from_nanos(self.deadline_nanos.load(Ordering::Relaxed))
    }

    /// Set the deadline from the output frame `period` ([`readback_deadline`]).
    pub fn set_frame_period(&self, period: Duration) {
        self.deadline_nanos
            .store(nanos_u64(readback_deadline(period)), Ordering::Relaxed);
    }

    /// Frames that returned [`Error::GpuDeadline`] (a miss or a fail-fast while
    /// stalled).
    #[must_use]
    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    /// Whether a missed readback is still held.
    #[must_use]
    pub fn is_stalled(&self) -> bool {
        self.lock().is_some()
    }

    /// Lock the stall slot, recovering a poisoned lock (the slot holds plain
    /// state; a panic elsewhere never leaves it half-written).
    fn lock(&self) -> MutexGuard<'_, Option<Stall<P>>> {
        self.stall
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn miss(&self, why: String) -> Error {
        self.misses.fetch_add(1, Ordering::Relaxed);
        Error::GpuDeadline(why)
    }
}

impl<P: PendingReadback> ReadbackGate<P> {
    /// The non-blocking pre-frame check. `Ok(())` when there is no stall (or it
    /// just resolved: the held readback is released and the GPU is used
    /// again). While the stalled readback is outstanding it returns
    /// [`Error::GpuDeadline`] immediately, or [`Error::GpuRuntime`] once it has
    /// been outstanding for the stall hold (the caller composites on the CPU).
    ///
    /// # Errors
    ///
    /// As above; never blocks.
    pub fn admit(&self) -> Result<()> {
        let mut slot = self.lock();
        let Some(stall) = slot.as_mut() else {
            return Ok(());
        };
        let resolved = match stall.pending.poll(None) {
            ReadbackPoll::Ready => true,
            ReadbackPoll::Failed(_) => !stall.pending.outstanding(),
            ReadbackPoll::Pending => false,
        };
        let held = stall.since.elapsed();
        if resolved {
            stall.pending.release();
            *slot = None;
            if self.stalls.load(Ordering::Relaxed).is_power_of_two() {
                tracing::info!(
                    stalled_ms = held.as_millis(),
                    "GPU readback recovered after {} ms",
                    held.as_millis()
                );
            }
            return Ok(());
        }
        drop(slot);
        if held >= self.stall_hold {
            return Err(Error::GpuRuntime(format!(
                "GPU stalled for {} ms (readback still outstanding)",
                held.as_millis()
            )));
        }
        Err(self.miss(format!(
            "readback still outstanding after {} ms",
            held.as_millis()
        )))
    }

    /// Wait, bounded by the deadline measured from `submitted`, for the fresh
    /// readback `pending`. Returns it ready to read.
    ///
    /// # Errors
    ///
    /// [`Error::GpuDeadline`] on a miss (the readback is held as the stall);
    /// [`Error::GpuRuntime`] when the readback failed (held as the stall only
    /// while part of it is still outstanding, else released).
    pub fn wait(&self, mut pending: P, submitted: Instant) -> Result<P> {
        let deadline = self.deadline();
        let due = submitted.checked_add(deadline).unwrap_or(submitted);
        loop {
            let remaining = due.saturating_duration_since(Instant::now());
            match pending.poll(Some(remaining)) {
                ReadbackPoll::Ready => return Ok(pending),
                ReadbackPoll::Failed(why) => {
                    if pending.outstanding() {
                        self.enter_stall(pending);
                    } else {
                        pending.release();
                    }
                    return Err(Error::GpuRuntime(why));
                }
                ReadbackPoll::Pending => {
                    if Instant::now() >= due {
                        self.enter_stall(pending);
                        return Err(self.miss(format!(
                            "readback missed its {} us deadline",
                            deadline.as_micros()
                        )));
                    }
                }
            }
        }
    }

    fn enter_stall(&self, pending: P) {
        let stalls = self
            .stalls
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        // A transition, never per tick; a GPU flapping between slow and
        // healthy is rate-limited to power-of-two stall counts.
        if stalls.is_power_of_two() {
            tracing::warn!(
                deadline_us = self.deadline().as_micros(),
                stalls,
                "GPU readback missed its deadline; repeating last-good until it completes"
            );
        }
        let mut slot = self.lock();
        if let Some(mut old) = slot.take() {
            // Unreachable in practice (admit clears the slot before any new
            // submit); never leak a mapped buffer if it happens.
            old.pending.release();
        }
        *slot = Some(Stall {
            pending,
            since: Instant::now(),
        });
    }
}

/// Why the clock got no picture for a tick (#1156).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissCause {
    /// The GPU did not finish within the readback deadline.
    Readback,
    /// The whole job (start of the worker, upload, submit, readback) took longer than
    /// the clock waits.
    JobWait,
    /// The worker was still at an earlier frame.
    Busy,
    /// The CPU fallback was not ready.
    CpuFallback,
}

impl MissCause {
    const fn index(self) -> usize {
        match self {
            Self::Readback => 0,
            Self::JobWait => 1,
            Self::Busy => 2,
            Self::CpuFallback => 3,
        }
    }
}

/// Device health shared by a GPU backend and its driver callbacks (issue
/// #415): once the device is lost (wgpu's device-lost callback, an
/// uncaptured device error, or a panic out of a device call), the backend
/// composites every later frame on the CPU reference, for good.
#[derive(Debug, Default)]
pub struct GpuHealth {
    lost: AtomicBool,
    reason: Mutex<Option<String>>,
    /// Every [`Error::GpuDeadline`] a backend returned to its caller.
    deadline_returns: AtomicU64,
    /// Of them, by [`MissCause`].
    misses: [AtomicU64; 4],
    /// Frames dispatched to the CPU reference fallback.
    cpu_fallback_frames: AtomicU64,
}

impl GpuHealth {
    /// Count one CPU-fallback frame; returns the new total.
    pub(crate) fn record_cpu_fallback(&self) -> u64 {
        self.cpu_fallback_frames
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1)
    }

    /// Frames dispatched to the CPU reference fallback so far.
    #[must_use]
    pub fn cpu_fallback_frames(&self) -> u64 {
        self.cpu_fallback_frames.load(Ordering::Relaxed)
    }

    /// Record the device as lost. Returns `true` the first time only (the
    /// caller logs the transition once).
    pub fn mark_lost(&self, reason: &str) -> bool {
        let mut slot = self
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let first = !self.lost.swap(true, Ordering::AcqRel);
        if first {
            *slot = Some(reason.to_owned());
        }
        first
    }

    /// Whether the device was lost.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Why the device was lost, once it was.
    #[must_use]
    pub fn reason(&self) -> Option<String> {
        self.reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Count one [`Error::GpuDeadline`] returned to the caller, and its cause.
    pub(crate) fn record_deadline_return(&self, cause: MissCause) {
        self.deadline_returns.fetch_add(1, Ordering::Relaxed);
        if let Some(count) = self.misses.get(cause.index()) {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Frames missed for `cause` so far.
    #[must_use]
    pub fn misses_for(&self, cause: MissCause) -> u64 {
        self.misses
            .get(cause.index())
            .map_or(0, |count| count.load(Ordering::Relaxed))
    }

    /// [`Error::GpuDeadline`]s returned to the caller so far.
    #[must_use]
    pub fn deadline_returns(&self) -> u64 {
        self.deadline_returns.load(Ordering::Relaxed)
    }
}

// --- the GPU-free chaos seam ---------------------------------------------------

/// The fake device shared by a [`SimulatedGpu`] and its control handle.
#[derive(Debug, Default)]
struct SimDevice {
    latency_nanos: AtomicU64,
    hung: AtomicBool,
    /// Polls that were allowed to block (a non-zero wait): the deterministic
    /// proof that a fail-fast frame never waited (no wall-clock assertion).
    blocking_polls: AtomicU64,
    /// Device lost: the next poll PANICS, exactly like wgpu 30's
    /// `Device::poll` on a non-timeout device error (`handle_error_fatal`).
    lost: AtomicBool,
    /// While set, "submit" blocks (a driver-side `queue.submit` that never
    /// returns), polled every millisecond until cleared.
    submit_blocked: AtomicBool,
    /// Frames delivered through the simulated GPU.
    gpu_frames: AtomicU64,
    /// The name of the thread the simulated GPU was dropped on (teardown
    /// probe: a hung device must never be torn down on the clock thread).
    dropped_on: Mutex<Option<String>>,
}

/// A simulated in-flight readback: ready `latency` after submit unless the
/// device is hung.
#[derive(Debug)]
struct SimPending {
    device: Arc<SimDevice>,
    ready_at: Instant,
}

impl PendingReadback for SimPending {
    #[allow(clippy::panic, clippy::manual_assert)] // reason: the seam reproduces wgpu's device-lost poll panic
    fn poll(&mut self, wait: Option<Duration>) -> ReadbackPoll {
        if self.device.lost.load(Ordering::Acquire) {
            panic!("Error in Device::poll: Parent device is lost (simulated)");
        }
        let ready =
            |p: &Self| !p.device.hung.load(Ordering::Acquire) && Instant::now() >= p.ready_at;
        if ready(self) {
            return ReadbackPoll::Ready;
        }
        let wait = wait.unwrap_or(Duration::ZERO);
        if wait.is_zero() {
            return ReadbackPoll::Pending;
        }
        self.device.blocking_polls.fetch_add(1, Ordering::Relaxed);
        // A blocked device wait: up to `wait`, or until the latency elapses.
        let sleep = if self.device.hung.load(Ordering::Acquire) {
            wait
        } else {
            wait.min(self.ready_at.saturating_duration_since(Instant::now()))
        };
        std::thread::sleep(sleep);
        if ready(self) {
            ReadbackPoll::Ready
        } else {
            ReadbackPoll::Pending
        }
    }

    fn outstanding(&self) -> bool {
        true
    }

    fn release(&mut self) {}
}

/// A **test seam** (never constructed in production): composes on the CPU
/// reference but routes every frame through the same [`ReadbackGate`] as the
/// GPU compositor, with a fake device controlled by [`SimulatedGpuControl`].
#[doc(hidden)]
#[derive(Debug)]
pub struct SimulatedGpu {
    device: Arc<SimDevice>,
    gate: ReadbackGate<SimPending>,
    /// Extra time each CPU-fallback frame costs (the chaos seam for a fallback
    /// slower than a tick, #395 INV-1); zero by default.
    cpu_fallback_cost_nanos: Arc<AtomicU64>,
    /// Stands in for the GPU compositor's surface-pool lock: admission and the
    /// readback of one frame happen under it (review MC-1).
    pool: Mutex<()>,
    /// Device loss as the backend recorded it.
    health: Arc<GpuHealth>,
}

impl SimulatedGpu {
    /// A simulated GPU whose readback completes `latency` after submit.
    #[must_use]
    pub fn new(latency: Duration) -> Arc<Self> {
        let device = Arc::new(SimDevice::default());
        device
            .latency_nanos
            .store(nanos_u64(latency), Ordering::Relaxed);
        Arc::new(Self {
            device,
            gate: ReadbackGate::default(),
            cpu_fallback_cost_nanos: Arc::new(AtomicU64::new(0)),
            pool: Mutex::new(()),
            health: Arc::new(GpuHealth::default()),
        })
    }

    /// Set the readback deadline from the output frame `period`.
    pub fn set_frame_period(&self, period: Duration) {
        self.gate.set_frame_period(period);
    }

    /// Frames that returned [`Error::GpuDeadline`].
    #[must_use]
    pub fn deadline_misses(&self) -> u64 {
        self.gate.misses()
    }

    /// Frames delivered through the simulated GPU.
    #[must_use]
    pub fn gpu_frames(&self) -> u64 {
        self.device.gpu_frames.load(Ordering::Relaxed)
    }

    /// Frames the run backend re-composited on the CPU.
    #[must_use]
    pub fn cpu_fallback_frames(&self) -> u64 {
        self.health.cpu_fallback_frames()
    }

    /// One "GPU" composite: admit, compose (CPU reference), "submit", then the
    /// bounded readback wait.
    ///
    /// # Errors
    ///
    /// The composite's own errors, [`Error::GpuDeadline`], [`Error::GpuRuntime`].
    pub fn composite(
        &self,
        canvas_w: u32,
        canvas_h: u32,
        canvas: CanvasColor,
        background: LinearRgba,
        tiles: &[Tile<'_>],
    ) -> Result<Nv12Image> {
        let _pool = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.gate.admit()?;
        let image = crate::pipeline::composite(canvas_w, canvas_h, canvas, background, tiles)?;
        while self.device.submit_blocked.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let submitted = Instant::now();
        let latency = Duration::from_nanos(self.device.latency_nanos.load(Ordering::Relaxed));
        let pending = SimPending {
            device: Arc::clone(&self.device),
            ready_at: submitted.checked_add(latency).unwrap_or(submitted),
        };
        self.gate.wait(pending, submitted)?;
        self.device.gpu_frames.fetch_add(1, Ordering::Relaxed);
        Ok(image)
    }
}

impl crate::offclock::FrameComposer for SimulatedGpu {
    fn compose_tiles(
        &self,
        canvas_w: u32,
        canvas_h: u32,
        canvas: CanvasColor,
        background: LinearRgba,
        tiles: &[Tile<'_>],
    ) -> Result<Nv12Image> {
        self.composite(canvas_w, canvas_h, canvas, background, tiles)
    }
}

impl crate::offclock::GpuComposer for SimulatedGpu {
    fn set_frame_period(&self, period: Duration) {
        self.gate.set_frame_period(period);
    }

    fn gate_misses(&self) -> u64 {
        self.gate.misses()
    }

    fn health(&self) -> Arc<GpuHealth> {
        Arc::clone(&self.health)
    }

    fn cpu_fallback_cost(&self) -> Option<Arc<AtomicU64>> {
        Some(Arc::clone(&self.cpu_fallback_cost_nanos))
    }
}

impl Drop for SimulatedGpu {
    fn drop(&mut self) {
        // Like wgpu's `Queue` drop (`wait_for_idle`): tearing the device down
        // waits for the stuck submission.
        while self.device.submit_blocked.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let name = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_owned();
        *self
            .device
            .dropped_on
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(name);
    }
}

/// Test control for a [`SimulatedGpu`]: change latency, hang and release the
/// fake device, read its counters.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct SimulatedGpuControl {
    sim: std::sync::Weak<SimulatedGpu>,
    device: Arc<SimDevice>,
}

impl SimulatedGpuControl {
    /// The control handle of `sim`. It holds the simulated GPU only weakly,
    /// so the backend alone decides where the simulated GPU is dropped.
    pub(crate) fn new(sim: &Arc<SimulatedGpu>) -> Self {
        Self {
            sim: Arc::downgrade(sim),
            device: Arc::clone(&sim.device),
        }
    }

    fn with_sim<R: Default>(&self, f: impl FnOnce(&SimulatedGpu) -> R) -> R {
        self.sim.upgrade().map(|s| f(&s)).unwrap_or_default()
    }

    /// Lose the device: the next readback poll panics like wgpu 30's.
    pub fn lose_device(&self) {
        self.device.lost.store(true, Ordering::Release);
    }

    /// Block "submit" until [`Self::unblock_submit`].
    pub fn block_submit(&self) {
        self.device.submit_blocked.store(true, Ordering::Release);
    }

    /// Let a blocked "submit" return.
    pub fn unblock_submit(&self) {
        self.device.submit_blocked.store(false, Ordering::Release);
    }

    /// Whether the backend recorded the device as lost.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.with_sim(|s| s.health.is_lost())
    }

    /// The thread the simulated GPU was dropped on, once it was dropped.
    #[must_use]
    pub fn dropped_on(&self) -> Option<String> {
        self.device
            .dropped_on
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Readbacks submitted from now on complete `latency` after submit.
    pub fn set_latency(&self, latency: Duration) {
        self.device
            .latency_nanos
            .store(nanos_u64(latency), Ordering::Relaxed);
    }

    /// Make every CPU-fallback frame cost `cost` extra on the calling thread
    /// (a fallback slower than a tick).
    pub fn set_cpu_fallback_cost(&self, cost: Duration) {
        self.with_sim(|s| {
            s.cpu_fallback_cost_nanos
                .store(nanos_u64(cost), Ordering::Relaxed);
        });
    }

    /// Hang the device: no readback completes until [`Self::release`].
    pub fn hang(&self) {
        self.device.hung.store(true, Ordering::Release);
    }

    /// Un-hang the device.
    pub fn release(&self) {
        self.device.hung.store(false, Ordering::Release);
    }

    /// Frames delivered through the simulated GPU.
    #[must_use]
    pub fn gpu_frames(&self) -> u64 {
        self.device.gpu_frames.load(Ordering::Relaxed)
    }

    /// Frames re-composited on the CPU after a stall hold.
    #[must_use]
    pub fn cpu_fallback_frames(&self) -> u64 {
        self.with_sim(SimulatedGpu::cpu_fallback_frames)
    }

    /// Every [`Error::GpuDeadline`] the backend returned to the engine.
    #[must_use]
    pub fn deadline_misses(&self) -> u64 {
        self.with_sim(|s| s.health.deadline_returns())
    }

    /// Whether a missed readback is still held.
    #[must_use]
    pub fn is_stalled(&self) -> bool {
        self.with_sim(|s| s.gate.is_stalled())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    // Generous slack for a loaded CI runner: only design bounds are asserted.
    const SLACK: Duration = Duration::from_millis(400);

    fn sim(latency: Duration, hold: Duration) -> (ReadbackGate<SimPending>, Arc<SimDevice>) {
        let device = Arc::new(SimDevice::default());
        device
            .latency_nanos
            .store(nanos_u64(latency), Ordering::Relaxed);
        (ReadbackGate::new(Duration::from_millis(10), hold), device)
    }

    fn submit(gate: &ReadbackGate<SimPending>, device: &Arc<SimDevice>) -> Result<SimPending> {
        gate.admit()?;
        let submitted = Instant::now();
        let latency = Duration::from_nanos(device.latency_nanos.load(Ordering::Relaxed));
        gate.wait(
            SimPending {
                device: Arc::clone(device),
                ready_at: submitted + latency,
            },
            submitted,
        )
    }

    #[test]
    fn deadline_is_half_a_period_capped_at_10ms() {
        let ns = |n: u64| Duration::from_nanos(n);
        assert_eq!(readback_deadline(ns(33_366_667)), MAX_READBACK_DEADLINE);
        assert_eq!(readback_deadline(ns(40_000_000)), MAX_READBACK_DEADLINE);
        assert_eq!(readback_deadline(ns(20_000_000)), MAX_READBACK_DEADLINE);
        assert_eq!(readback_deadline(ns(16_666_667)), ns(8_333_333));
        assert_eq!(readback_deadline(ns(8_333_333)), ns(4_166_666));
        assert_eq!(readback_deadline(Duration::ZERO), MAX_READBACK_DEADLINE);
        let gate: ReadbackGate<SimPending> = ReadbackGate::default();
        assert_eq!(gate.deadline(), UNCLOCKED_READBACK_DEADLINE);
        gate.set_frame_period(ns(16_666_667));
        assert_eq!(gate.deadline(), ns(8_333_333));
    }

    #[test]
    fn on_time_readback_is_ok() {
        let (gate, device) = sim(Duration::from_millis(1), STALL_HOLD);
        for _ in 0..5 {
            submit(&gate, &device).unwrap();
        }
        assert_eq!(gate.misses(), 0);
        assert!(!gate.is_stalled());
    }

    #[test]
    fn slow_readback_misses_within_the_deadline_then_recovers() {
        // A hung device stands in for "slower than the deadline": the miss is
        // then deterministic (a sleep overshoot on a loaded runner cannot turn
        // it into an on-time readback, as a fixed 60 ms latency could).
        let (gate, device) = sim(Duration::from_millis(1), STALL_HOLD);
        device.hung.store(true, Ordering::Release);
        let t = Instant::now();
        let err = submit(&gate, &device).unwrap_err();
        let took = t.elapsed();
        assert!(matches!(err, Error::GpuDeadline(_)), "{err:?}");
        assert!(
            took >= Duration::from_millis(10),
            "returned before the deadline: {took:?}"
        );
        assert!(took < Duration::from_millis(10) + SLACK, "{took:?}");
        assert!(gate.is_stalled());
        assert_eq!(gate.misses(), 1);
        // Outstanding: the next frame fails fast, with no blocking poll.
        let blocking = device.blocking_polls.load(Ordering::Relaxed);
        let err = submit(&gate, &device).unwrap_err();
        assert!(matches!(err, Error::GpuDeadline(_)), "{err:?}");
        assert_eq!(
            device.blocking_polls.load(Ordering::Relaxed),
            blocking,
            "a fail-fast frame must never wait on the device"
        );
        assert_eq!(gate.misses(), 2);
        // Once the readback lands, the next frame recovers by itself.
        device.hung.store(false, Ordering::Release);
        submit(&gate, &device).unwrap();
        assert!(!gate.is_stalled());
        assert_eq!(gate.misses(), 2);
    }

    #[test]
    fn hung_device_holds_then_hands_frames_to_the_cpu_then_recovers() {
        let hold = Duration::from_millis(50);
        let (gate, device) = sim(Duration::from_millis(1), hold);
        device.hung.store(true, Ordering::Release);
        assert!(matches!(submit(&gate, &device), Err(Error::GpuDeadline(_))));
        assert!(matches!(submit(&gate, &device), Err(Error::GpuDeadline(_))));
        std::thread::sleep(hold);
        let blocking = device.blocking_polls.load(Ordering::Relaxed);
        let err = submit(&gate, &device).unwrap_err();
        assert!(matches!(err, Error::GpuRuntime(_)), "{err:?}");
        assert_eq!(
            device.blocking_polls.load(Ordering::Relaxed),
            blocking,
            "the stall hold must not wait on the device"
        );
        assert_eq!(
            gate.misses(),
            2,
            "a CPU-fallback frame is not a deadline miss"
        );
        device.hung.store(false, Ordering::Release);
        submit(&gate, &device).unwrap();
        assert!(!gate.is_stalled());
    }

    /// Review MC-1: two concurrent composites on one hung device. Admission
    /// is checked under the pool lock, so the second never submits while the
    /// first's readback is held: exactly one readback ever waits out the
    /// deadline, the other fails fast.
    #[test]
    fn concurrent_composites_never_pass_admission_past_a_held_readback() {
        let sim = SimulatedGpu::new(Duration::from_millis(1));
        sim.set_frame_period(Duration::from_millis(40));
        sim.device.hung.store(true, Ordering::Release);
        let canvas = CanvasColor::default();
        let barrier = std::sync::Barrier::new(2);
        let results: Vec<Result<Nv12Image>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        sim.composite(16, 16, canvas, LinearRgba::TRANSPARENT, &[])
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(results
            .iter()
            .all(|r| matches!(r, Err(Error::GpuDeadline(_)))));
        // One held readback, two misses (one waited, one failed fast), and the
        // stall was entered exactly once: no second submit replaced it.
        assert_eq!(sim.deadline_misses(), 2);
        assert_eq!(sim.gate.stalls.load(Ordering::Relaxed), 1);
        assert!(sim.gate.is_stalled());
    }

    #[test]
    fn simulated_backend_counts_cpu_fallback_and_recovers() {
        let (backend, control) =
            crate::backend::RunBackend::simulated_gpu(Duration::from_millis(1)).unwrap();
        backend.set_frame_period(Duration::from_millis(40));
        let canvas = CanvasColor::default();
        let run = || backend.composite(16, 16, canvas, LinearRgba::TRANSPARENT, &[]);
        run().unwrap();
        assert_eq!(control.gpu_frames(), 1);
        control.hang();
        assert!(matches!(run(), Err(Error::GpuDeadline(_))));
        std::thread::sleep(STALL_HOLD);
        // Past the hold: the run backend composites THIS frame on the CPU.
        run().unwrap();
        assert_eq!(control.cpu_fallback_frames(), 1);
        assert_eq!(backend.gpu_cpu_fallback_frames(), 1);
        assert_eq!(backend.gpu_deadline_misses(), 1);
        control.release();
        run().unwrap();
        assert_eq!(control.gpu_frames(), 2);
        assert!(!control.is_stalled());
    }
}
