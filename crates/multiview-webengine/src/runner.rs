//! Capture producer to immutable artifact handoff. Management-worker calls only.
//!
//! Encoded bytes are streamed directly into a quota-bound `Pending` writer.
//! A child success marker and a successful exit are both required before commit.
//!
//! The whole transfer is one thread over nonblocking pipes polled against the
//! absolute deadline and the cancellation flag. There are no helper threads to
//! join, so a descendant that escapes the process group (`setsid`) and keeps a
//! pipe open can never stall the caller: after the leader exits, pipes are
//! drained only as far as data is already available.
use crate::{
    artifact::{Artifact, ArtifactId, ArtifactStore, Provenance},
    capture::{Capture, Tools},
    resource::{Monitor, ResourceSample},
};
use rustix::{
    event::{poll, PollFd, PollFlags, Timespec},
    fs::{fcntl_setfl, OFlags},
    process::{kill_process_group, waitid, Pid, Signal, WaitId, WaitIdOptions},
};
use std::{
    io::{self, Read, Write},
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Longest completion line retained from the producer's status stream.
const MAX_STATUS_LINE: usize = 8192;
const CHUNK: usize = 64 * 1024;

/// Owns the producer's process group. The group id is the leader's pid, which
/// stays reserved while the leader is a zombie, so signals are only ever sent
/// before the leader is reaped (`reaped` is set by the single reaping call).
pub(crate) struct ChildGuard {
    pub(crate) child: Child,
    pub(crate) reaped: bool,
}
impl ChildGuard {
    fn pid(&self) -> Option<Pid> {
        Pid::from_raw(self.child.id().try_into().ok()?)
    }
    /// Inspect leader exit WITHOUT reaping it, keeping the pid/pgid reserved.
    pub(crate) fn leader_exited(&self) -> bool {
        !self.reaped
            && self.pid().is_some_and(|pid| {
                matches!(
                    waitid(
                        WaitId::Pid(pid),
                        WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT
                    ),
                    Ok(Some(_))
                )
            })
    }
    pub(crate) fn sweep(&self) {
        if !self.reaped {
            if let Some(pid) = self.pid() {
                let _ = kill_process_group(pid, Signal::KILL);
            }
        }
    }
    /// Stop everything in the group, then reap the leader exactly once.
    pub(crate) fn terminate(&mut self) -> Option<std::process::ExitStatus> {
        if self.reaped {
            return None;
        }
        if let Some(pid) = self.pid() {
            if !self.leader_exited() {
                // Give the host a bounded opportunity to close the browser.
                let _ = kill_process_group(pid, Signal::TERM);
                for _ in 0..20 {
                    if self.leader_exited() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            // Leader is still unreaped here, so the group id cannot be reused.
            let _ = kill_process_group(pid, Signal::KILL);
        }
        let status = self.child.wait().ok();
        self.reaped = true;
        status
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Internal producer script, embedded to avoid loading mutable caller scripts.
const HOST: &str = include_str!("browser_host.cjs");

/// Cancellation and absolute deadline shared with the management scheduler.
#[derive(Clone, Copy)]
pub struct Control<'a> {
    /// Raised when the job is cancelled.
    pub cancelled: &'a AtomicBool,
    /// Absolute producer deadline.
    pub deadline: Instant,
}
impl Control<'_> {
    pub(crate) fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "capture cancelled",
            ))
        } else if Instant::now() >= self.deadline {
            Err(io::Error::new(io::ErrorKind::TimedOut, "capture expired"))
        } else {
            Ok(())
        }
    }
}

/// One bounded line assembled from a status stream.
pub(crate) enum Line<'a> {
    /// Complete line (no newline), at most [`MAX_STATUS_LINE`] bytes.
    Text(&'a [u8]),
    /// Line exceeded the bound; only a prefix was retained and it is withheld.
    Oversize,
}

/// Bounded line assembler: memory never exceeds [`MAX_STATUS_LINE`] however
/// noisy the stream. Blank lines are skipped.
#[derive(Default)]
pub(crate) struct LineSplit {
    current: Vec<u8>,
    overflow: bool,
}
impl LineSplit {
    pub(crate) fn push(&mut self, bytes: &[u8], mut on_line: impl FnMut(Line<'_>)) {
        for piece in bytes.split_inclusive(|b| *b == b'\n') {
            let newline = piece.last() == Some(&b'\n');
            let part = piece
                .get(..piece.len() - usize::from(newline))
                .unwrap_or(&[]);
            let room = MAX_STATUS_LINE - self.current.len();
            let keep = part.get(..room).unwrap_or(part);
            self.current.extend_from_slice(keep);
            self.overflow |= part.len() > room;
            if newline {
                self.end_line(&mut on_line);
            }
        }
    }
    /// Flush an unterminated final line.
    pub(crate) fn finish(&mut self, mut on_line: impl FnMut(Line<'_>)) {
        self.end_line(&mut on_line);
    }
    fn end_line(&mut self, on_line: &mut impl FnMut(Line<'_>)) {
        let blank = !self.overflow && self.current.iter().all(u8::is_ascii_whitespace);
        if !blank {
            if self.overflow {
                on_line(Line::Oversize);
            } else {
                on_line(Line::Text(&self.current));
            }
        }
        self.current.clear();
        self.overflow = false;
    }
}

/// Receiver of the producer's status stream (stderr).
pub(crate) trait StatusSink {
    /// Called with each chunk read; must stay bounded in memory.
    fn push(&mut self, bytes: &[u8]);
}

/// Final nonempty status line seen so far.
#[derive(Default)]
enum Last {
    #[default]
    Missing,
    Line(Vec<u8>),
    Oversize,
}

/// Keeps only the last nonempty status line, bounded; the rest is discarded.
#[derive(Default)]
pub(crate) struct LineTail {
    split: LineSplit,
    last: Last,
}
impl StatusSink for LineTail {
    fn push(&mut self, bytes: &[u8]) {
        let last = &mut self.last;
        self.split.push(bytes, |line| record(last, &line));
    }
}
fn record(last: &mut Last, line: &Line<'_>) {
    *last = match line {
        Line::Oversize => Last::Oversize,
        Line::Text(t) => Last::Line(t.to_vec()),
    };
}
impl LineTail {
    pub(crate) fn finish(mut self) -> Option<Vec<u8>> {
        let last = &mut self.last;
        self.split.finish(|line| record(last, &line));
        match self.last {
            Last::Line(line) => Some(line),
            _ => None,
        }
    }
}

fn set_nonblocking(fd: &impl std::os::fd::AsFd) -> io::Result<()> {
    fcntl_setfl(fd, OFlags::NONBLOCK).map_err(io::Error::from)
}

/// Read one chunk if available. `Ok(None)` is EOF; `Some(false)` is no data now.
fn read_some(
    stream: &mut impl Read,
    buffer: &mut [u8],
    mut sink: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<Option<bool>> {
    loop {
        return match stream.read(buffer) {
            Ok(0) => Ok(None),
            Ok(n) => sink(buffer.get(..n).unwrap_or_default()).map(|()| Some(true)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Some(false)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => Err(e),
        };
    }
}

/// Nonblocking stdin/stdout/stderr transfer state of one producer.
pub(crate) struct Pump<S: StatusSink> {
    request: Vec<u8>,
    written: usize,
    input: Option<ChildStdin>,
    output: Option<ChildStdout>,
    status: Option<ChildStderr>,
    sink: S,
    buffer: Vec<u8>,
}
impl<S: StatusSink> Pump<S> {
    /// Close every pipe and hand back the status sink.
    fn into_sink(self) -> S {
        self.sink
    }
    /// Advance every stream without blocking. Returns whether any data moved.
    pub(crate) fn step(&mut self, pending: &mut impl Write) -> io::Result<bool> {
        let mut moved = false;
        if let Some(stdin) = self.input.as_mut() {
            let rest = self.request.get(self.written..).unwrap_or_default();
            match stdin.write(rest) {
                Ok(n) => {
                    moved |= n > 0;
                    self.written += n;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                // The host closed stdin early; its exit status decides.
                Err(_) => self.written = self.request.len(),
            }
            if self.written >= self.request.len() {
                self.input = None;
            }
        }
        if let Some(stream) = self.output.as_mut() {
            match read_some(stream, &mut self.buffer, |b| pending.write_all(b))? {
                None => self.output = None,
                Some(got) => moved |= got,
            }
        }
        if let Some(stream) = self.status.as_mut() {
            let sink = &mut self.sink;
            match read_some(stream, &mut self.buffer, |b| {
                sink.push(b);
                Ok(())
            })? {
                None => self.status = None,
                Some(got) => moved |= got,
            }
        }
        Ok(moved)
    }
    fn wait_ready(&self) -> io::Result<()> {
        let mut fds = Vec::with_capacity(3);
        if let Some(s) = self.input.as_ref() {
            fds.push(PollFd::new(s, PollFlags::OUT));
        }
        if let Some(s) = self.output.as_ref() {
            fds.push(PollFd::new(s, PollFlags::IN));
        }
        if let Some(s) = self.status.as_ref() {
            fds.push(PollFd::new(s, PollFlags::IN));
        }
        let wait = Timespec {
            tv_sec: 0,
            tv_nsec: 20_000_000,
        };
        match poll(&mut fds, Some(&wait)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

/// Counts bytes forwarded to the pending writer.
pub(crate) struct Counted<'a, W: Write> {
    pub(crate) inner: &'a mut W,
    pub(crate) written: u64,
}
impl<W: Write> Write for Counted<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written += u64::try_from(n).unwrap_or(0);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Pump until the leader exits, then drain only data already queued: a
/// descendant that escaped the group and holds a pipe open cannot stall us.
fn transfer<S: StatusSink>(
    guard: &ChildGuard,
    pump: &mut Pump<S>,
    pending: &mut impl Write,
    control: Control<'_>,
    observer: &mut dyn FnMut(ResourceSample),
) -> io::Result<()> {
    let mut exited = false;
    let mut monitor = Monitor::new(guard.child.id());
    loop {
        control.check()?;
        if !exited {
            if let Some(sample) = monitor.as_mut().and_then(|m| m.poll(Instant::now())) {
                observer(sample);
            }
        }
        if !exited && guard.leader_exited() {
            exited = true;
            // Final sample while the zombie leader is still readable and
            // before the group is swept.
            if let Some(m) = monitor.as_mut() {
                observer(m.finish(Instant::now()));
            }
            guard.sweep();
        }
        let moved = pump.step(pending)?;
        if exited {
            if moved {
                continue;
            }
            return Ok(());
        }
        if !moved {
            pump.wait_ready()?;
        }
    }
}

/// Outcome of one finished producer process.
pub(crate) struct ProducerRun<S> {
    /// Whether any media byte reached the pending writer.
    pub(crate) wrote: bool,
    /// Exact media byte count forwarded.
    pub(crate) bytes: u64,
    /// Status sink after the stream ended.
    pub(crate) sink: S,
    /// Reaped leader exit status.
    pub(crate) exit: std::process::ExitStatus,
}

/// Spawn `command` in its own process group with piped stdio, feed `request` on
/// stdin, forward stdout into `pending` and stderr into `sink`, all through the
/// bounded nonblocking pump. The group is always killed and the leader reaped
/// before this returns, on success and on every error path. The caller must
/// set the environment, working directory and arguments; no shell is involved.
pub(crate) fn run_producer<S: StatusSink>(
    mut command: Command,
    request: Vec<u8>,
    sink: S,
    pending: &mut impl Write,
    control: Control<'_>,
    observer: &mut dyn FnMut(ResourceSample),
) -> io::Result<ProducerRun<S>> {
    command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut guard = ChildGuard {
        child: command.spawn()?,
        reaped: false,
    };
    let mut pump = Pump {
        request,
        written: 0,
        input: guard.child.stdin.take(),
        output: guard.child.stdout.take(),
        status: guard.child.stderr.take(),
        sink,
        buffer: vec![0; CHUNK],
    };
    if let Some(s) = &pump.input {
        set_nonblocking(s)?;
    }
    if let Some(s) = &pump.output {
        set_nonblocking(s)?;
    }
    if let Some(s) = &pump.status {
        set_nonblocking(s)?;
    }
    let mut counted = Counted {
        inner: pending,
        written: 0,
    };
    transfer(&guard, &mut pump, &mut counted, control, observer)?;
    let bytes = counted.written;
    let sink = pump.into_sink();
    let exit = guard
        .terminate()
        .ok_or_else(|| io::Error::other("producer wait failed"))?;
    Ok(ProducerRun {
        wrote: bytes > 0,
        bytes,
        sink,
        exit,
    })
}

/// Marker payload of an error returned by the artifact commit itself: the
/// commit may or may not be durable, so the reserved ID needs reconciliation.
#[derive(Debug)]
pub struct CommitUncertain;
impl std::fmt::Display for CommitUncertain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("artifact commit outcome uncertain")
    }
}
impl std::error::Error for CommitUncertain {}
/// Whether `error` came from the artifact commit (see [`CommitUncertain`]).
#[must_use]
pub fn is_commit_uncertain(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<CommitUncertain>().is_some())
}

/// Spawn the embedded browser host for `capture` with a Rust-owned private
/// profile/home/temp/cwd and feed it the request (including any resolved
/// credential) over stdin only — never argv or environment. The returned
/// directory guard must outlive every child, which `run_producer` reaps.
fn run_host(
    tools: &Tools,
    capture: &Capture,
    verify: bool,
    pending: &mut impl Write,
    control: Control<'_>,
    observer: &mut dyn FnMut(ResourceSample),
    preview: bool,
) -> io::Result<(tempfile::TempDir, ProducerRun<LineTail>, std::path::PathBuf)> {
    // Declared before the guard: dropped after every child has been reaped.
    let private = tempfile::Builder::new().prefix("conspect-web-").tempdir()?;
    let mut dirs = std::fs::DirBuilder::new();
    dirs.mode(0o700);
    let (profile, home, temp, cwd) = (
        private.path().join("profile"),
        private.path().join("home"),
        private.path().join("tmp"),
        private.path().join("cwd"),
    );
    for dir in [&profile, &home, &temp, &cwd] {
        dirs.create(dir)?;
    }
    let source = capture.windy.as_ref().map_or_else(
        || serde_json::json!({"kind":"html","document":capture.document}),
        |view| serde_json::json!({"kind":"windy","view":view}),
    );
    let preview_path = private.path().join("windy-preview.json");
    // May carry a resolved credential: it only ever goes to the child's stdin.
    let request = serde_json::to_vec(&serde_json::json!({
        "browser":tools.browser, "ffmpeg":tools.ffmpeg, "profile":profile,
        "width":capture.width,"height":capture.height,"fps":capture.fps,"frames":capture.frames,
        "source": source,
        "background": capture.background,
        "gl": tools.gl,
        "capture": capture.effective_capture(),
        "timing": capture.capture.timing, "frame_ms": capture.capture.frame_ms,
        "end_hold_ms": capture.capture.end_hold_ms, "max_steps": capture.capture.max_steps,
        "output_cadence": capture.output_cadence,
        "verify": verify, "preview": preview && capture.windy.is_some(), "preview_path": preview_path,
    }))?;
    let mut command = Command::new(&tools.node);
    command
        .args([
            "-e",
            &HOST
                .replace("/*WINDY_TEMPLATE*/", include_str!("template_windy.cjs"))
                .replace(
                    "/*WINDY_CATALOG*/",
                    &format!("return {};", include_str!("windy-catalog.json")),
                )
                .replace("/*MOV_COLOR*/", include_str!("mov_color.cjs"))
                .replace("/*STEP_PLAN*/", include_str!("step_plan.cjs")),
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("TMPDIR", &temp)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .current_dir(&cwd);
    let run = run_producer(
        command,
        request,
        LineTail::default(),
        pending,
        control,
        observer,
    )?;
    Ok((private, run, preview_path))
}

/// Outcome of a bounded Windy Premium login check ([`verify_premium`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PremiumVerdict {
    /// Logged in and `settings_subscription` names Premium.
    Premium,
    /// The site refused the email/password.
    Rejected,
    /// Logged in, but the account carries no Premium subscription.
    NotPremium,
    /// The check could not complete (network, page change, deadline, tools).
    Unavailable,
}
impl PremiumVerdict {
    /// Stable wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Premium => "premium",
            Self::Rejected => "rejected",
            Self::NotPremium => "not_premium",
            Self::Unavailable => "unavailable",
        }
    }
    /// Map the host's final status line (never content-bearing) to a verdict.
    fn from_status(exit_ok: bool, line: Option<&[u8]>) -> Self {
        let line = line.unwrap_or_default();
        if exit_ok {
            let marker: Option<serde_json::Value> = serde_json::from_slice(line).ok();
            let ok = marker.as_ref().is_some_and(|m| {
                m.get("event").and_then(serde_json::Value::as_str) == Some("premium_verify")
                    && m.get("premium").and_then(serde_json::Value::as_bool) == Some(true)
            });
            return if ok { Self::Premium } else { Self::Unavailable };
        }
        match line {
            b"Windy login rejected" => Self::Rejected,
            b"Windy account has no Premium" => Self::NotPremium,
            _ => Self::Unavailable,
        }
    }
}

/// Bounded login check: open Windy in a private throwaway profile, log in with
/// `credentials` (stdin only) and read `localStorage.settings_subscription`.
/// Produces no artifact. Call on a management blocking worker.
/// # Errors
/// Invalid tools/request, cancellation, or a process/pipe failure; a page or
/// site failure is the [`PremiumVerdict::Unavailable`] verdict instead.
pub fn verify_premium(
    tools: &Tools,
    credentials: crate::capture::WindyCredentials,
    control: Control<'_>,
) -> io::Result<PremiumVerdict> {
    let capture = Capture {
        width: 1280,
        height: 720,
        fps: 1,
        frames: 2,
        document: String::new(),
        background: crate::capture::Background::Opaque,
        windy: Some(crate::capture::WindyView {
            // The radar page reliably renders the login control (spike-proven).
            lat: -33.87,
            lon: 151.21,
            zoom: 7,
            overlay: "radar".into(),
            model: None,
            history_minutes: None,
            forecast_minutes: None,
            terms_accepted: true,
            require_premium: true,
            credentials: Some(credentials),
        }),
        capture: crate::capture::CaptureOptions {
            mode: Some(crate::capture::CaptureMode::Realtime),
            ..crate::capture::CaptureOptions::default()
        },
        // A login check produces no artifact: nothing to conform.
        output_cadence: None,
    };
    capture.validate()?;
    tools.validate()?;
    control.check()?;
    let mut sink = io::sink();
    let (private, run, _) = run_host(
        tools,
        &capture,
        true,
        &mut sink,
        control,
        &mut |_| {},
        false,
    )?;
    drop(private);
    control.check()?;
    let line = run.sink.finish();
    Ok(PremiumVerdict::from_status(
        run.exit.success() && !run.wrote,
        line.as_deref(),
    ))
}

/// Run one bounded capture and commit only successful producer output.
///
/// `allow` authorizes the trusted producer identity before any process starts.
/// The caller retains the returned ID and acquires an artifact pin for handoff.
/// The producer runs with a cleared environment, a Rust-owned private
/// profile/home/temp/cwd that is removed only after every child is dead.
/// # Errors
/// Any cancellation (`Interrupted`), expiry (`TimedOut`), quota
/// (`StorageFull`), process, protocol or persistence error prevents success.
pub fn run_capture(
    store: &mut ArtifactStore,
    provenance: Provenance,
    maximum_bytes: u64,
    tools: &Tools,
    capture: &Capture,
    control: Control<'_>,
    allow: impl FnOnce(&Provenance) -> bool,
) -> io::Result<Artifact> {
    run_capture_with_pending(
        store,
        provenance,
        maximum_bytes,
        tools,
        capture,
        control,
        allow,
        |_| Ok(()),
    )
}

/// [`run_capture`] with a reservation hook: `reserved` is called with the
/// artifact ID IMMEDIATELY after the store reserved it and BEFORE any process is
/// spawned or any byte is written. If it fails, nothing runs and the unpublished
/// pending write is dropped. An error returned by the artifact commit carries
/// [`CommitUncertain`] (see [`is_commit_uncertain`]).
/// # Errors
/// As [`run_capture`], plus any error of `reserved`.
#[allow(clippy::too_many_arguments)]
pub fn run_capture_with_pending(
    store: &mut ArtifactStore,
    provenance: Provenance,
    maximum_bytes: u64,
    tools: &Tools,
    capture: &Capture,
    control: Control<'_>,
    allow: impl FnOnce(&Provenance) -> bool,
    reserved: impl FnMut(&ArtifactId) -> io::Result<()>,
) -> io::Result<Artifact> {
    run_capture_observed(
        store,
        provenance,
        maximum_bytes,
        tools,
        capture,
        control,
        allow,
        reserved,
        &mut |_| {},
    )
}

/// [`run_capture_with_pending`] that also reports a [`ResourceSample`] of the
/// producer's whole process tree (descendants included) at 1 Hz from the pump.
/// # Errors
/// As [`run_capture_with_pending`].
#[allow(clippy::too_many_arguments)]
pub fn run_capture_observed(
    store: &mut ArtifactStore,
    provenance: Provenance,
    maximum_bytes: u64,
    tools: &Tools,
    capture: &Capture,
    control: Control<'_>,
    allow: impl FnOnce(&Provenance) -> bool,
    reserved: impl FnMut(&ArtifactId) -> io::Result<()>,
    observer: &mut dyn FnMut(ResourceSample),
) -> io::Result<Artifact> {
    run_capture_with_origin(
        store,
        provenance,
        maximum_bytes,
        tools,
        capture,
        control,
        allow,
        reserved,
        observer,
        false,
        false,
    )
    .map(|(artifact, _)| artifact)
}

// Only exact host constants cross the producer boundary. The journal and
// API receive stable reason codes, never an untrusted line or its prefix.
#[derive(Debug)]
pub(crate) struct WindyFailure(pub(crate) &'static str);
impl std::fmt::Display for WindyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for WindyFailure {}
const WINDY_ERRORS: &[(&[u8], &str)] = &[
    (
        b"Windy requested layer unavailable",
        "windy_map_unavailable",
    ),
    (b"Windy map requests did not settle", "windy_tiles_pending"),
    (b"radar step did not settle", "windy_frame_timeout"),
    (
        b"Windy changed or incomplete during capture",
        "windy_frame_changed",
    ),
    (
        b"weather timeline unavailable",
        "windy_timeline_unavailable",
    ),
    (b"weather range unavailable", "windy_range_unavailable"),
    (
        b"Windy page chrome visible in capture",
        "windy_controls_visible",
    ),
    (b"Windy login rejected", "windy_login_rejected"),
    (b"Windy login did not complete", "windy_login_incomplete"),
    (b"Windy login form unavailable", "windy_login_incomplete"),
    (b"Windy Premium session lost", "windy_premium_lost"),
    (b"Windy account has no Premium", "windy_premium_required"),
    (b"Windy history requires Premium", "windy_premium_required"),
    (
        b"radar loop has fewer than 2 distinct frames",
        "windy_static",
    ),
    (
        b"radar layer did not render (GL unavailable?)",
        "windy_gl_unavailable",
    ),
];
pub(crate) fn known_windy_code(code: &str) -> Option<&'static str> {
    WINDY_ERRORS
        .iter()
        .find_map(|&(_, name)| (name == code).then_some(name))
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_capture_with_origin(
    store: &mut ArtifactStore,
    provenance: Provenance,
    maximum_bytes: u64,
    tools: &Tools,
    capture: &Capture,
    control: Control<'_>,
    allow: impl FnOnce(&Provenance) -> bool,
    mut reserved: impl FnMut(&ArtifactId) -> io::Result<()>,
    observer: &mut dyn FnMut(ResourceSample),
    scheduled: bool,
    disposable_preview: bool,
) -> io::Result<(Artifact, Option<std::sync::Arc<crate::preview::Preview>>)> {
    capture.validate()?;
    tools.validate()?;
    control.check()?;
    let mut pending = store.begin(provenance, maximum_bytes, allow)?;
    if scheduled {
        pending.mark_scheduled();
    }
    if disposable_preview && !scheduled {
        pending.mark_disposable_preview();
    }
    reserved(pending.id())?;
    let started_at_ms = epoch_ms();
    let (private, run, preview_path) = run_host(
        tools,
        capture,
        false,
        &mut pending,
        control,
        observer,
        !scheduled,
    )?;
    let (wrote, tail, exit) = (run.wrote, run.sink, run.exit);
    if !exit.success() {
        if capture.windy.is_some() {
            if let Some(code) = tail.finish().and_then(|line| {
                WINDY_ERRORS
                    .iter()
                    .find_map(|&(raw, name)| (line == raw).then_some(name))
            }) {
                return Err(io::Error::other(WindyFailure(code)));
            }
        }
        return Err(io::Error::other("capture producer failed"));
    }
    let line = tail
        .finish()
        .ok_or_else(|| io::Error::other("capture completion missing"))?;
    let marker: serde_json::Value = serde_json::from_slice(&line)
        .map_err(|_| io::Error::other("capture completion missing"))?;
    if !completion_valid(capture, &marker) {
        return Err(io::Error::other("capture completion invalid"));
    }
    control.check()?;
    if let Some(view) = &capture.windy {
        pending.set_windy(windy_facts(capture, view, &marker, started_at_ms)?);
    }
    // Only a commit that had content can be uncertain.
    let artifact = pending.complete().map_err(|e| {
        if wrote {
            io::Error::new(e.kind(), CommitUncertain)
        } else {
            e
        }
    })?;
    let preview = if !scheduled && capture.windy.is_some() {
        let parsed = crate::preview::Preview::read(&preview_path).map(|mut preview| {
            std::sync::Arc::make_mut(&mut preview)
                .windy
                .clone_from(&artifact.windy);
            preview
        });
        let _ = std::fs::remove_file(&preview_path);
        parsed
    } else {
        None
    };
    drop(private);
    Ok((artifact, preview))
}

fn windy_facts(
    capture: &Capture,
    view: &crate::capture::WindyView,
    marker: &serde_json::Value,
    started_at_ms: u64,
) -> io::Result<crate::artifact::WindyFacts> {
    let mode = capture.effective_capture();
    let count = |key: &str| {
        marker
            .get(key)?
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
    };
    let input_frames = count("frames").ok_or_else(|| io::Error::other("invalid frame count"))?;
    let encoded_frames = if capture.output_cadence.is_some() {
        count("output_frames").ok_or_else(|| io::Error::other("invalid output frame count"))?
    } else {
        input_frames
    };
    let cadence = capture
        .output_cadence
        .unwrap_or(crate::capture::OutputCadence {
            num: capture.fps,
            den: 1,
        });
    let radar_range = marker
        .get("radar_start_ms")
        .and_then(serde_json::Value::as_u64)
        .zip(
            marker
                .get("radar_end_ms")
                .and_then(serde_json::Value::as_u64),
        )
        .filter(|&(start, end)| {
            mode == crate::capture::CaptureMode::Steps
                && start > 0
                && start < end
                && end <= 8_640_000_000_000_000
        });
    let (model, weather_range, forecast_steps) = weather_metadata(capture, view, marker)?;
    let facts = crate::artifact::WindyFacts {
        model,
        history_minutes: view.history_minutes,
        forecast_minutes: view.forecast_minutes,
        weather_start_ms: weather_range.map(|r| r.0),
        weather_end_ms: weather_range.map(|r| r.1),
        forecast_steps,
        started_at_ms,
        finished_at_ms: epoch_ms(),
        overlay: view.overlay.clone(),
        lat: view.lat,
        lon: view.lon,
        zoom: view.zoom,
        width: capture.width,
        height: capture.height,
        premium_requested: view.require_premium,
        mode,
        input_frames,
        encoded_frames,
        output_fps_num: cadence.num,
        output_fps_den: cadence.den,
        steps_kept: marker
            .get("steps_kept")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u8::try_from(v).ok())
            .filter(|&v| (2..=capture.capture.max_steps).contains(&u32::from(v))),
        radar_start_ms: radar_range.map(|r| r.0),
        radar_end_ms: radar_range.map(|r| r.1),
        timing: capture.capture.timing,
        frame_ms: capture.capture.frame_ms,
        end_hold_ms: capture.capture.end_hold_ms,
        hold_frames: if mode == crate::capture::CaptureMode::Steps {
            u32::try_from(crate::capture::frames_for_ms(
                capture.capture.end_hold_ms,
                capture.fps,
            ))
            .unwrap_or_default()
            .min(input_frames)
        } else {
            0
        },
    };
    Ok(facts)
}

type WeatherMetadata = (Option<String>, Option<(u64, u64)>, Option<u32>);

fn weather_metadata(
    capture: &Capture,
    view: &crate::capture::WindyView,
    marker: &serde_json::Value,
) -> io::Result<WeatherMetadata> {
    let invalid = || io::Error::other("invalid Windy completion metadata");
    let model = match marker.get("model") {
        None | Some(serde_json::Value::Null) if view.model.is_none() => None,
        Some(serde_json::Value::String(id)) if view.accepts_reported_model(id) => Some(id.clone()),
        _ => return Err(invalid()),
    };
    let range = match (marker.get("weather_start_ms"), marker.get("weather_end_ms")) {
        (None, None) | (Some(serde_json::Value::Null), Some(serde_json::Value::Null)) => None,
        (Some(start), Some(end)) => {
            let start = start.as_u64().ok_or_else(invalid)?;
            let end = end.as_u64().ok_or_else(invalid)?;
            if start == 0 || start > end || end > 8_640_000_000_000_000 {
                return Err(invalid());
            }
            Some((start, end))
        }
        _ => return Err(invalid()),
    };
    let forecast_steps = match marker.get("forecast_steps") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => {
            let count = value.as_u64().ok_or_else(invalid)?;
            let limit = if capture.effective_capture() == crate::capture::CaptureMode::Steps {
                marker
                    .get("steps_kept")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
                    .min(u64::from(capture.capture.max_steps))
                    .min(48)
            } else {
                0
            };
            if count > limit {
                return Err(invalid());
            }
            Some(u32::try_from(count).map_err(|_| invalid())?)
        }
    };
    Ok((model, range, forecast_steps))
}

fn epoch_ms() -> u64 {
    u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

/// Whether the producer's `capture_complete` record matches the request.
fn completion_valid(capture: &crate::capture::Capture, marker: &serde_json::Value) -> bool {
    // Realtime writes exactly `frames`; steps writes a producer-derived count
    // that is still bounded by the frame cap and reports at least two kept steps.
    let frames = marker.get("frames").and_then(serde_json::Value::as_u64);
    let frames_ok = match capture.effective_capture() {
        crate::capture::CaptureMode::Realtime => frames == Some(u64::from(capture.frames)),
        crate::capture::CaptureMode::Steps => {
            frames.is_some_and(|f| (2..=u64::from(crate::capture::MAX_FRAMES)).contains(&f))
                && marker
                    .get("steps_kept")
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|k| {
                        (2..=u64::from(capture.capture.max_steps.min(48))).contains(&k)
                    })
        }
    };
    // A conformed MOV must carry exactly the frame count the `fps` filter
    // yields for the written input (see `OutputCadence::conformed_frames`).
    let conform_ok = capture.output_cadence.is_none_or(|cadence| {
        frames.is_some_and(|f| {
            marker
                .get("output_frames")
                .and_then(serde_json::Value::as_u64)
                == Some(cadence.conformed_frames(f, capture.fps))
        })
    });
    marker.get("event").and_then(serde_json::Value::as_str) == Some("capture_complete")
        && frames_ok
        && conform_ok
        && (capture.background != crate::capture::Background::Transparent
            || marker.get("alpha").and_then(serde_json::Value::as_bool) == Some(true))
}

#[cfg(test)]
mod verdict_tests {
    use super::PremiumVerdict as V;
    #[test]
    fn status_lines_map_to_typed_verdicts() {
        let ok = br#"{"event":"premium_verify","premium":true}"#;
        assert_eq!(V::from_status(true, Some(ok)), V::Premium);
        assert_eq!(V::from_status(true, None), V::Unavailable);
        assert_eq!(
            V::from_status(true, Some(b"{\"event\":\"capture_complete\"}")),
            V::Unavailable
        );
        assert_eq!(V::from_status(false, Some(ok)), V::Unavailable);
        assert_eq!(
            V::from_status(false, Some(b"Windy login rejected")),
            V::Rejected
        );
        assert_eq!(
            V::from_status(false, Some(b"Windy account has no Premium")),
            V::NotPremium
        );
        assert_eq!(
            V::from_status(false, Some(b"capture failed")),
            V::Unavailable
        );
    }
}

#[cfg(test)]
mod weather_metadata_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    fn capture() -> Capture {
        serde_json::from_value(serde_json::json!({
            "width":1280,"height":720,"fps":5,"frames":5,"document":"",
            "windy":{"lat":0,"lon":0,"zoom":5,"overlay":"wind","terms_accepted":true,"require_premium":false}
        })).unwrap()
    }
    #[test]
    fn equal_and_historical_weather_ranges_are_not_wall_clock_ranges() {
        let c = capture();
        let view = c.windy.as_ref().unwrap();
        for (start, end) in [(1000, 1000), (1000, 2000)] {
            let facts = windy_facts(&c, view, &serde_json::json!({"frames":5,"model":"ecmwf","weather_start_ms":start,"weather_end_ms":end,"forecast_steps":0}), 9000).unwrap();
            assert_eq!(facts.weather_start_ms, Some(start));
            assert_eq!(facts.weather_end_ms, Some(end));
        }
        let facts = windy_facts(&c, view, &serde_json::json!({"frames":5}), 9000).unwrap();
        assert_eq!(facts.model, None);
        let old = serde_json::to_value(&facts).unwrap();
        assert!(old.get("model").is_none());
        assert!(old.get("weather_start_ms").is_none());
        assert_eq!(
            serde_json::from_value::<crate::artifact::WindyFacts>(old).unwrap(),
            facts
        );
    }
    #[test]
    fn completion_rejects_untrusted_models_ranges_and_counts() {
        let c = capture();
        let view = c.windy.as_ref().unwrap();
        for extra in [
            serde_json::json!({"model":"https://example.com"}),
            serde_json::json!({"model":"ecmwfWaves"}),
            serde_json::json!({"weather_start_ms":2000,"weather_end_ms":1000}),
            serde_json::json!({"weather_start_ms":0,"weather_end_ms":1000}),
            serde_json::json!({"weather_start_ms":1000}),
            serde_json::json!({"weather_start_ms":1000,"weather_end_ms":8_640_000_000_000_001_u64}),
            serde_json::json!({"weather_start_ms":"1000","weather_end_ms":2000}),
            serde_json::json!({"forecast_steps":1}),
        ] {
            assert!(weather_metadata(&c, view, &extra).is_err(), "{extra}");
        }
        let mut c = capture();
        c.windy.as_mut().unwrap().model = Some("ecmwf".into());
        assert!(weather_metadata(&c, c.windy.as_ref().unwrap(), &serde_json::json!({})).is_err());
    }
}
