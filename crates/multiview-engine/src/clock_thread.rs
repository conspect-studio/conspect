//! The **dedicated output-clock thread** (issue #311, ADR-0109, invariant #1).
//!
//! Each program's tick loop runs on its own named OS thread instead of a
//! `tokio::spawn`ed task on the runtime that also runs the control plane. On
//! that thread the loop is driven by [`block_on`], a minimal single-future
//! executor with no reactor and no timer wheel, and the production
//! [`RealtimePacer`](crate::RealtimePacer) waits for each tick with
//! [`sleep_until`]: a blocking **absolute-deadline** sleep against the
//! monotonic clock.
//!
//! * **Linux**: `clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME)` through
//!   rustix's safe wrapper (the engine stays `forbid(unsafe_code)`; rustix owns
//!   the syscall), with the thread's timer slack lowered to 1 ns
//!   (`PR_SET_TIMERSLACK`) so the kernel does not coalesce the wakeup by its
//!   default 50 µs.
//! * **macOS / Windows** (and any other target): a portable fallback —
//!   relative `std::thread::sleep`s of at most half the time left (a late wake
//!   still lands before the deadline), then a short busy spin (never `yield`,
//!   which depresses priority on macOS) over the last [`SPIN_MARGIN`].
//!
//! Every wait is sized from the tick's absolute deadline (`seed + pts_at(n)`,
//! from the integer tick counter), re-read after every wakeup, so a sleep that
//! overshoots or returns early never accumulates (no relative-sleep drift). The
//! wait is split into steps of at most [`STOP_POLL`] so a raised
//! [`StopSignal`](crate::StopSignal) is observed promptly.
//!
//! The thread optionally lowers its niceness ([`CLOCK_NICE`]) where the process
//! is permitted to (`CAP_SYS_NICE`); it never requires it and logs the outcome.
//! On Linux it also asks the fair scheduler for a short request size
//! ([`CLOCK_SLICE`], no privilege needed): the measured cause of the wake
//! lateness on a loaded host (#311 reopen, ADR-0109 §8).

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use crate::clock::TimeSource;
use crate::runtime::StopSignal;

/// The longest single sleep step before the stop signal is re-checked. Matches
/// the async pacer's poll bound, so shutdown latency is unchanged (~10 ms).
pub const STOP_POLL: Duration = Duration::from_millis(10);

/// Portable fallback only: how long before the deadline the fallback stops
/// sleeping and busy-spins instead (at most 1.5% of a core at 30 fps). Covers the macOS/Windows sleep
/// overshoot so the tick is not emitted a whole sleep quantum late.
pub const SPIN_MARGIN: Duration = Duration::from_micros(500);

/// The niceness the clock thread asks for (Linux, best effort). Only applied if
/// the process may lower niceness; otherwise the thread runs at the default
/// priority and says so in the log. Never `SCHED_FIFO`: a real-time policy can
/// starve the host if a bug ever made the loop spin.
pub const CLOCK_NICE: i32 = -10;

/// The EEVDF request size the clock thread asks for (Linux 6.12+, no
/// privilege). With the default ~3 ms request a clock thread waking on a core
/// that a CPU-bound decoder or control-plane worker holds waits for that
/// worker's slice; a 0.3 ms request gives the waking clock an earlier virtual
/// deadline so it runs first. It does not change the thread's weight, so the
/// clock cannot take more than its fair share (unlike `SCHED_FIFO`).
/// Measured on a 2-core contention rig (6 bursty CPU-bound neighbours):
/// wake p99 13 ms → 3 ms (#311 reopen, ADR-0109 §8).
pub const CLOCK_SLICE: Duration = Duration::from_micros(300);

thread_local! {
    static ON_CLOCK_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// This thread has its scheduling. It gets it at its first wait for a tick and not
    /// at its start: a clock thread may first set a whole run up, and every thread it
    /// started then would inherit the clock's niceness (#1156).
    static TUNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the calling thread is a dedicated output-clock thread started by
/// [`spawn`]. The production pacer uses the blocking precise sleep only here;
/// anywhere else (a tokio worker) it keeps the async sleep, so it can never
/// block an executor thread.
#[must_use]
pub fn on_clock_thread() -> bool {
    ON_CLOCK_THREAD.with(std::cell::Cell::get)
}

/// Block the calling (clock) thread until `source` reaches `deadline_nanos` or
/// `stop` is raised, whichever comes first.
///
/// Must only be called on a dedicated clock thread ([`on_clock_thread`]): it
/// blocks the OS thread. Each step is sized from the absolute deadline and
/// capped at [`STOP_POLL`]; the source is re-read after every wakeup, so an
/// early or late wakeup never accumulates into drift.
pub fn sleep_until(deadline_nanos: i64, source: &dyn TimeSource, stop: &StopSignal) {
    sleep_until_or(deadline_nanos, source, &|| stop.is_stopped());
}

/// [`sleep_until`] with an arbitrary stop predicate, checked before every
/// step (each at most [`STOP_POLL`] of real time, including the portable
/// fallback's final spin), so a caller with more than one stop — a per-output
/// clock observes both the run's stop and its own — returns within one
/// [`STOP_POLL`] of either being raised, even on a time source that never
/// reaches the deadline.
pub fn sleep_until_or(deadline_nanos: i64, source: &dyn TimeSource, stopped: &dyn Fn() -> bool) {
    tune_before_the_first_tick();
    let poll = i64::try_from(STOP_POLL.as_nanos()).unwrap_or(i64::MAX);
    loop {
        if stopped() {
            return;
        }
        let remaining = deadline_nanos.saturating_sub(source.now_nanos());
        if remaining <= 0 {
            return;
        }
        if !platform_step(remaining, poll, deadline_nanos, source, stopped) {
            return;
        }
    }
}

/// Give a clock thread its scheduling, once, when it first waits for a tick. Every way to
/// wait for a tick calls this. Nothing happens on any other thread.
pub(crate) fn tune_before_the_first_tick() {
    if on_clock_thread() && !TUNED.with(|tuned| tuned.replace(true)) {
        let scheduling = tune_current_thread();
        let thread = std::thread::current();
        tracing::info!(clock_thread = thread.name(), %scheduling, "output clock thread ticks");
    }
}

/// Linux: one absolute `clock_nanosleep` step of at most `poll`. Returns
/// `true` to re-check (the caller re-reads the source after every wake).
#[cfg(target_os = "linux")]
fn platform_step(
    remaining: i64,
    poll: i64,
    _deadline: i64,
    _source: &dyn TimeSource,
    _stopped: &dyn Fn() -> bool,
) -> bool {
    use rustix::thread::{clock_nanosleep_absolute, ClockId};
    use rustix::time::{clock_gettime, Timespec};
    // Convert "deadline in `nanos`" to an ABSOLUTE CLOCK_MONOTONIC instant and
    // sleep with TIMER_ABSTIME: an interrupted sleep (EINTR) resumes against the
    // same instant instead of restarting a relative interval. The two clock
    // reads are back to back (tens of ns); the caller re-reads its source after.
    // No `unsafe` here: rustix's `clock_nanosleep_absolute` is the safe wrapper
    // (it owns the raw syscall), so the engine stays `forbid(unsafe_code)`.
    let nanos = remaining.min(poll);
    let now = clock_gettime(ClockId::Monotonic);
    let total = i128::from(now.tv_sec)
        .saturating_mul(1_000_000_000)
        .saturating_add(i128::from(now.tv_nsec))
        .saturating_add(i128::from(nanos.max(0)));
    let target = Timespec {
        tv_sec: i64::try_from(total / 1_000_000_000).unwrap_or(i64::MAX),
        tv_nsec: i64::try_from(total % 1_000_000_000).unwrap_or(0),
    };
    loop {
        match clock_nanosleep_absolute(ClockId::Monotonic, &target) {
            Err(rustix::io::Errno::INTR) => {}
            // `Ok`, or an error the absolute sleep cannot recover from: return
            // and let the caller re-read the time source (never spin forever).
            _ => return true,
        }
    }
}

/// Portable fallback (macOS, Windows, other targets). There is no absolute
/// sleep in `std`, and the OS may wake a relative sleep late by an amount that
/// grows with its length (macOS timer coalescing leeway; Windows timer
/// resolution). So never sleep more than HALF the time left (or [`STOP_POLL`]):
/// even a wake late by 100% of the request lands before the deadline. Once
/// within [`SPIN_MARGIN`], busy-spin on the time source to the deadline —
/// never `thread::yield_now`, which on macOS (`swtch_pri`) depresses the
/// thread's priority for a scheduler quantum. Returns `false` once the
/// deadline is reached.
#[cfg(not(target_os = "linux"))]
fn platform_step(
    remaining: i64,
    poll: i64,
    deadline: i64,
    source: &dyn TimeSource,
    stopped: &dyn Fn() -> bool,
) -> bool {
    let margin = i64::try_from(SPIN_MARGIN.as_nanos()).unwrap_or(0);
    if remaining > margin {
        let half = (remaining / 2).min(poll);
        std::thread::sleep(Duration::from_nanos(u64::try_from(half).unwrap_or(0)));
        return true;
    }
    // The spin is bounded in REAL time by STOP_POLL and checks the stop, so a
    // source that never reaches the deadline (a frozen test clock) cannot
    // hold the thread here; on a real source it ends within SPIN_MARGIN.
    let spin_started = std::time::Instant::now();
    while source.now_nanos() < deadline {
        if stopped() || spin_started.elapsed() >= STOP_POLL {
            return true;
        }
        std::hint::spin_loop();
    }
    false
}

/// Wakes the clock thread by unparking it.
struct ThreadWaker(std::thread::Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Drive `future` to completion on the calling thread.
///
/// A minimal executor: poll; on `Pending` park until woken. On a clock thread
/// the production pacer blocks inside `poll` (its wait has no `.await`), so the
/// loop normally completes each tick in a single poll and never parks; the park
/// path only serves futures that genuinely wait (for example a cooperative test
/// pacer, whose wakeups are immediate outside a tokio runtime).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        std::thread::park();
    }
}

/// A clock thread panicked; the payload's message when it was a string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClockThreadPanic(pub String);

impl std::fmt::Display for ClockThreadPanic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "output clock thread panicked: {}", self.0)
    }
}

/// The handle to a running clock thread: await [`ClockThread::join`] from async
/// code (it never blocks an executor thread) or check [`ClockThread::is_finished`].
#[derive(Debug)]
pub struct ClockThread<T> {
    result: tokio::sync::oneshot::Receiver<Result<T, ClockThreadPanic>>,
    finished: Arc<AtomicBool>,
    name: String,
}

impl<T> ClockThread<T> {
    /// Await the thread's result without blocking the caller's executor. A
    /// panic on the thread is returned as [`ClockThreadPanic`], never resumed
    /// into the caller.
    ///
    /// # Errors
    ///
    /// [`ClockThreadPanic`] if the body panicked (or the thread vanished without
    /// reporting, which is reported the same way).
    pub async fn join(self) -> Result<T, ClockThreadPanic> {
        match self.result.await {
            Ok(result) => result,
            Err(_closed) => Err(ClockThreadPanic(format!(
                "{} ended without reporting",
                self.name
            ))),
        }
    }

    /// Whether the body has returned (or panicked). Wait-free. Once `true`,
    /// the result has already been delivered: [`Self::join`] resolves
    /// without waiting.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// The OS thread name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Start a dedicated, named output-clock thread running `body`.
///
/// The thread marks itself as a clock thread (so the production pacer uses the
/// precise blocking sleep), applies the best-effort scheduling tweaks, enters
/// the caller's tokio runtime context if there is one (so a stray
/// `tokio::spawn` from a hook lands on that runtime instead of panicking — the
/// clock itself never awaits it), runs `body` under `catch_unwind`, and sends
/// the result to the [`ClockThread`] handle. The thread is detached: a body that
/// cannot observe its stop is shed by the caller's bounded join, never joined
/// forever.
///
/// # Errors
///
/// The OS refused to create the thread.
pub fn spawn<T, F>(name: &str, body: F) -> std::io::Result<ClockThread<T>>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let finished = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&finished);
    let runtime = tokio::runtime::Handle::try_current().ok();
    // Linux limits thread names to 15 bytes; keep the readable prefix.
    let thread_name: String = name.chars().take(15).collect();
    let label = name.to_owned();
    std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            ON_CLOCK_THREAD.with(|on| on.set(true));
            tracing::info!(clock_thread = %label, "output clock thread started");
            let _runtime = runtime.as_ref().map(tokio::runtime::Handle::enter);
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body))
                .map_err(|payload| ClockThreadPanic(panic_message(payload.as_ref())));
            if let Err(panic) = &outcome {
                tracing::error!(clock_thread = %label, %panic, "output clock thread panicked");
            }
            // The result is delivered BEFORE `finished` is raised, so a caller
            // that saw `is_finished()` gets it from `join` without waiting.
            let _ = tx.send(outcome);
            done.store(true, Ordering::Release);
        })?;
    Ok(ClockThread {
        result: rx,
        finished,
        name: name.to_owned(),
    })
}

/// Run a tick-loop future that **borrows** from the caller on a dedicated,
/// named clock thread and await its output (#311).
///
/// For loops that cannot be `'static` (they borrow the caller's publisher,
/// pipeline or engine), the loop runs on a scoped thread: inside a
/// multi-thread tokio runtime the caller's worker is handed off with
/// `block_in_place` (the runtime keeps scheduling every other task on its
/// remaining workers) and the scoped clock thread drives `future` with
/// [`block_on`], with the clock-thread marker set and the runtime context
/// entered. Outside a multi-thread runtime (a `current_thread` test runtime,
/// where `block_in_place` is not allowed) the future is awaited inline as
/// before — still correct, just not on a dedicated thread.
///
/// A panic on the clock thread is resumed on the caller after the thread has
/// ended, exactly as awaiting the future inline would have.
///
/// # Errors
///
/// The OS refused to create the thread (the loop never ran).
pub async fn run_on_clock_thread<F>(name: &str, future: F) -> std::io::Result<F::Output>
where
    F: Future + Send,
    F::Output: Send,
{
    let runtime = match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            handle
        }
        _ => return Ok(future.await),
    };
    let thread_name: String = name.chars().take(15).collect();
    let label = name.to_owned();
    let outcome = tokio::task::block_in_place(|| {
        std::thread::scope(|scope| {
            let spawned = std::thread::Builder::new()
                .name(thread_name)
                .spawn_scoped(scope, || {
                    ON_CLOCK_THREAD.with(|on| on.set(true));
                    tracing::info!(clock_thread = %label, "output clock thread started");
                    let _runtime = runtime.enter();
                    block_on(future)
                });
            spawned.map(std::thread::ScopedJoinHandle::join)
        })
    });
    match outcome {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(error) => {
            tracing::error!(clock_thread = %name, %error, "could not start the output clock thread");
            Err(error)
        }
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// Best-effort scheduling for the calling clock thread; returns a one-line
/// description for the log. Never fails the thread.
#[cfg(target_os = "linux")]
fn tune_current_thread() -> String {
    let slack = match rustix::thread::set_current_timer_slack(std::num::NonZeroU64::new(1)) {
        Ok(()) => "timer slack 1 ns".to_owned(),
        Err(error) => format!("timer slack unchanged ({error})"),
    };
    // Linux niceness is per thread: PRIO_PROCESS with the thread id.
    let tid = rustix::thread::gettid();
    let nice = match rustix::process::setpriority_process(Some(tid), CLOCK_NICE) {
        Ok(()) => format!("nice {CLOCK_NICE}"),
        Err(error) => format!("default priority (nice {CLOCK_NICE} not permitted: {error})"),
    };
    // After the niceness: `sched_setattr` keeps whatever nice value is current.
    let slice = multiview_clocksys::set_current_thread_slice(
        u64::try_from(CLOCK_SLICE.as_nanos()).unwrap_or(u64::MAX),
    );
    format!("clock_nanosleep(TIMER_ABSTIME), {slack}, {nice}, {slice}")
}

#[cfg(not(target_os = "linux"))]
fn tune_current_thread() -> String {
    // macOS: QoS user-interactive (no privilege needed); a no-op elsewhere.
    let class = multiview_clocksys::raise_current_thread();
    format!(
        "halving sleep + {} µs spin, {class}",
        SPIN_MARGIN.as_micros()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{ManualTimeSource, MonotonicTimeSource};

    #[test]
    fn sleep_until_reaches_the_deadline_and_never_returns_early() {
        let source = MonotonicTimeSource::new();
        let stop = StopSignal::new();
        for step in [1_000_000_i64, 3_000_000, 15_000_000] {
            let deadline = source.now_nanos() + step;
            sleep_until(deadline, &source, &stop);
            assert!(source.now_nanos() >= deadline, "woke before the deadline");
        }
    }

    #[test]
    fn sleep_until_observes_stop_on_an_unreachable_deadline() {
        let source = ManualTimeSource::new();
        let stop = StopSignal::new();
        let raiser = stop.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            raiser.stop();
        });
        let started = std::time::Instant::now();
        sleep_until(i64::MAX, &source, &stop);
        assert!(started.elapsed() < Duration::from_secs(5));
        t.join().ok();
    }

    #[test]
    fn spawn_marks_the_thread_and_reports_a_panic_as_an_error() {
        let rt = tokio::runtime::Builder::new_current_thread().build().ok();
        let Some(rt) = rt else { return };
        assert!(!on_clock_thread());
        let marked = spawn("clock-test", on_clock_thread).ok();
        let marked = marked.map(|h| rt.block_on(h.join()));
        assert_eq!(marked, Some(Ok(true)));
        let panicked = spawn("clock-panic", || -> u8 { panic!("boom") }).ok();
        let panicked = panicked.map(|h| rt.block_on(h.join()));
        assert_eq!(panicked, Some(Err(ClockThreadPanic("boom".to_owned()))));
    }

    /// Linux niceness is per thread: `setpriority(PRIO_PROCESS, tid)` changes
    /// only the named thread (setpriority(2), NOTES). Raising it (+5) needs no
    /// privilege, so this checks the call targets the clock thread alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn niceness_by_thread_id_changes_only_that_thread() {
        use rustix::process::{getpriority_process, setpriority_process};
        let before = getpriority_process(None).unwrap_or(0);
        let inside = std::thread::spawn(move || {
            let tid = rustix::thread::gettid();
            let set = setpriority_process(Some(tid), before + 5);
            (set.is_ok(), getpriority_process(Some(tid)).ok())
        })
        .join()
        .ok();
        assert_eq!(inside, Some((true, Some(before + 5))));
        assert_eq!(
            getpriority_process(None).ok(),
            Some(before),
            "process unchanged"
        );
    }

    /// #1156: a clock thread first sets a run up. What it starts then must not get the
    /// clock's niceness; the clock raises itself at its first wait. Without the right to
    /// raise, its timer slack shows the same moment.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_clock_thread_is_tuned_at_its_first_wait_and_not_before() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let slack = || rustix::thread::current_timer_slack().unwrap();
        let seen = spawn("clock-late", move || {
            let before = slack();
            let child = std::thread::spawn(multiview_clocksys::current_nice);
            let child = child.join().unwrap();
            let own = multiview_clocksys::current_nice();
            let source = MonotonicTimeSource::new();
            sleep_until(source.now_nanos() + 1_000, &source, &StopSignal::new());
            (before, child == own, slack())
        })
        .unwrap();
        let (before, inherited_plain, after) = rt.block_on(seen.join()).unwrap();
        assert_ne!(before, 1, "tuned before it ticks");
        assert!(inherited_plain);
        assert_eq!(after, 1, "tuned once it ticks");
    }

    /// #311 reopen: a clock thread asks for the short EEVDF request size and
    /// says so in its scheduling line; a kernel without custom slices is
    /// reported, never an error.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_clock_thread_requests_the_short_slice() {
        let rt = tokio::runtime::Builder::new_current_thread().build().ok();
        let Some(rt) = rt else { return };
        let line = spawn("clock-slice", tune_current_thread)
            .ok()
            .map(|h| rt.block_on(h.join()));
        let Some(Ok(line)) = line else {
            panic!("clock thread failed: {line:?}");
        };
        assert!(
            line.contains("EEVDF slice 300 µs") || line.contains("kernel has no custom slice"),
            "{line}"
        );
    }

    /// #343 review P1-A2: once `is_finished()` is true the result is already
    /// delivered, so `join` is ready on its FIRST poll (a bounded join after
    /// `is_finished` can never park).
    #[test]
    fn join_is_ready_on_the_first_poll_once_finished() {
        for _ in 0..200 {
            let handle = spawn("clock-ready", || 5_u8).unwrap();
            while !handle.is_finished() {
                std::hint::spin_loop();
            }
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            let mut join = std::pin::pin!(handle.join());
            assert_eq!(join.as_mut().poll(&mut cx), Poll::Ready(Ok(5)));
        }
    }

    /// #343 review P1-I1: `sleep_until_or` observes an external stop within
    /// one `STOP_POLL` on a source that never reaches the deadline.
    #[test]
    fn sleep_until_or_observes_a_predicate_on_a_frozen_source() {
        let source = ManualTimeSource::new();
        let flag = Arc::new(AtomicBool::new(false));
        let raiser = Arc::clone(&flag);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            raiser.store(true, Ordering::Release);
        });
        let started = std::time::Instant::now();
        sleep_until_or(1_000, &source, &|| flag.load(Ordering::Acquire));
        assert!(started.elapsed() < Duration::from_secs(2));
        // The deadline 1 µs away on a frozen source: on the portable path this
        // is the spin phase, which must be bounded and stop-aware too.
        t.join().ok();
    }

    #[test]
    fn block_on_drives_a_future_that_yields() {
        let out = block_on(async {
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            7
        });
        assert_eq!(out, 7);
    }
}
