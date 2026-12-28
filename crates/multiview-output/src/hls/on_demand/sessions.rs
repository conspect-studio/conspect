//! On-demand per-source HLS: sessions that exist only while someone is watching.
//!
//! [`SessionManager`] owns the lifecycle and [`router`] the public surface at
//! `/hls/source/{id}/…`. The encode itself sits behind [`SessionFactory`], so
//! this module stays pure Rust and is compiled in every build.
//!
//! Isolation (invariants #1/#10, `docs/architecture/on-demand-hls.md`): nothing
//! here is reachable from the output clock. Sessions run on their own threads,
//! the engine never holds a lock taken here, and a stuck worker is abandoned
//! rather than awaited. An abandoned worker keeps its capacity slot until it
//! really exits, so stuck encoders cannot pile up.
//!
//! No session means no thread: the supervisor exists only while a session does.
use multiview_clocksys::SpawnAs as _;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{ConnectInfo, Path as UrlPath, Request, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

use crate::hls::http::{serve_file, with_hls_cors};

/// The directory under an HLS directory holding every session. It is refused by
/// the output mounts, so session media is reachable only through the gate.
pub const ON_DEMAND_DIR: &str = ".on-demand";
/// The playlist name of every session.
pub const PLAYLIST: &str = "index.m3u8";
/// Every segment name starts with this, then the run's generation.
pub const SEGMENT_PREFIX: &str = "g";
/// Distinct viewers tracked per session (bounded against address churn).
const MAX_TRACKED_VIEWERS: usize = 256;
/// How often a waiting first request looks for the first playlist.
const READY_POLL: Duration = Duration::from_millis(50);
/// `Retry-After` for a session that is still starting.
const RETRY_STARTING_SECS: u32 = 2;
/// `Retry-After` for a refusal at the session cap.
const RETRY_CAPACITY_SECS: u32 = 30;
/// Most records kept for status: one per published entry at the IPTV limit.
const MAX_RECORDS: usize = 512;

/// The limits of one session, resolved from `[iptv.on_demand]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLimits {
    /// Non-reused accepted publication generation, including source replacements.
    pub publication: u64,
    /// Stop after this long with no playlist or segment request.
    pub idle_timeout: Duration,
    /// Maximum concurrent sessions.
    pub max_sessions: usize,
    /// Longest wait of a first playlist request.
    pub first_segment_timeout: Duration,
    /// Target segment length in whole seconds.
    pub segment_seconds: u32,
    /// Segments listed in the playlist.
    pub window_segments: usize,
    /// Disk bound of one session in bytes.
    pub max_session_bytes: u64,
    /// Whole frames per second.
    pub fps: u32,
    /// Video bit rate in bits per second.
    pub video_bit_rate: usize,
    /// Longest picture edge.
    pub max_longest_edge: u32,
    /// Whether a hardware encoder may be opened at all.
    pub hardware_allowed: bool,
    /// Most sessions on a hardware encoder at once.
    pub max_hardware_sessions: usize,
    /// The host's hardware encoder session limit.
    pub hardware_session_ceiling: u32,
    /// Hardware sessions kept free for the program encoder.
    pub hardware_reserved_sessions: u32,
}

impl Default for SessionLimits {
    fn default() -> Self {
        Self {
            publication: 0,
            idle_timeout: Duration::from_secs(60),
            max_sessions: 2,
            first_segment_timeout: Duration::from_secs(8),
            segment_seconds: 2,
            window_segments: 5,
            max_session_bytes: 64 * 1024 * 1024,
            fps: 25,
            video_bit_rate: 2_500_000,
            max_longest_edge: 1280,
            hardware_allowed: true,
            max_hardware_sessions: 1,
            hardware_session_ceiling: 3,
            hardware_reserved_sessions: 1,
        }
    }
}

/// Supervision timing. Fixed in production; tests shorten it.
#[derive(Debug, Clone, Copy)]
pub struct ManagerOptions {
    /// Supervisor cadence while a session exists.
    pub poll: Duration,
    /// A worker silent for this long is failed and abandoned.
    pub stall_timeout: Duration,
    /// A cancelled worker that has not exited by now is abandoned.
    pub stop_timeout: Duration,
    /// Minimum gap between a failure and the next start of that source.
    pub restart_backoff: Duration,
    /// A client counts as a viewer for this long after its last request.
    pub viewer_window: Duration,
}

impl Default for ManagerOptions {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(250),
            stall_timeout: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(5),
            restart_backoff: Duration::from_secs(1),
            viewer_window: Duration::from_secs(30),
        }
    }
}

/// Whether a source may be served, and with which limits.
pub trait PublicationGate: Send + Sync + 'static {
    /// The limits when `source_id` is published on demand, else `None`. May
    /// block briefly; never called on an async worker thread.
    fn check(&self, source_id: &str) -> Option<SessionLimits>;
}

/// Runs the encode of one session on the session's own thread.
pub trait SessionFactory: Send + Sync + 'static {
    /// Encode until [`SessionHandle::cancelled`], publishing [`PLAYLIST`] and
    /// segments into [`SessionHandle::dir`].
    ///
    /// # Errors
    /// A human-readable reason, shown to operators and never to viewers.
    fn run(&self, session: &SessionHandle) -> Result<(), String>;
}

/// A session's lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// No session is running.
    Idle,
    /// Started; no playlist yet.
    Starting,
    /// Publishing.
    Running,
    /// Told to stop; the worker has not exited yet.
    Stopping,
    /// The last run failed; the next request restarts it.
    Failed,
}

impl SessionState {
    /// The stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Failed => "failed",
        }
    }
}

/// One source's session, as an operator sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    /// The source id.
    pub source_id: String,
    /// The lifecycle state.
    pub state: SessionState,
    /// The last failure, kept until a later run succeeds in publishing.
    pub last_error: Option<String>,
    /// Distinct clients seen within the viewer window.
    pub viewers: usize,
    /// Unix seconds of the last playlist or segment request.
    pub last_request_unix: Option<i64>,
    /// The encoder in use, once one is open.
    pub encoder: Option<String>,
    /// Frames encoded by the current or last run.
    pub frames_encoded: u64,
    /// Output ticks skipped because the encode fell behind.
    pub frames_dropped: u64,
    /// Encoded bytes produced by the current or last run.
    pub bytes: u64,
}

/// The per-run state a worker and the supervisor share. All atomics, so a
/// stuck worker can never hold anything the supervisor or a request needs.
struct Run {
    source_id: String,
    generation: u64,
    dir: PathBuf,
    limits: SessionLimits,
    cancel: AtomicBool,
    finished: AtomicBool,
    ready: AtomicBool,
    started: Instant,
    beat_ms: AtomicU64,
    last_request_ms: AtomicU64,
    last_request_unix: AtomicU64,
    cancelled_ms: AtomicU64,
    frames: AtomicU64,
    dropped: AtomicU64,
    bytes: AtomicU64,
    encoder: Mutex<Option<String>>,
    viewers: Mutex<HashMap<IpAddr, Instant>>,
}

impl Run {
    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn touch(&self, peer: Option<IpAddr>, window: Duration) {
        self.last_request_ms
            .store(self.elapsed_ms(), Ordering::Release);
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.last_request_unix.store(unix, Ordering::Release);
        if let Some(peer) = peer {
            let now = Instant::now();
            let mut viewers = lock(&self.viewers);
            if viewers.len() >= MAX_TRACKED_VIEWERS && !viewers.contains_key(&peer) {
                viewers.retain(|_, seen| now.duration_since(*seen) < window);
            }
            if viewers.len() < MAX_TRACKED_VIEWERS || viewers.contains_key(&peer) {
                viewers.insert(peer, now);
            }
        }
    }

    fn viewer_count(&self, window: Duration) -> usize {
        let now = Instant::now();
        lock(&self.viewers)
            .values()
            .filter(|seen| now.duration_since(**seen) < window)
            .count()
    }

    fn request_cancel(&self) {
        if !self.cancel.swap(true, Ordering::AcqRel) {
            self.cancelled_ms
                .store(self.elapsed_ms(), Ordering::Release);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    fn since(&self, mark: &AtomicU64) -> Duration {
        Duration::from_millis(
            self.elapsed_ms()
                .saturating_sub(mark.load(Ordering::Acquire)),
        )
    }
}

/// The worker's view of its session.
pub struct SessionHandle {
    run: Arc<Run>,
}

impl SessionHandle {
    /// The source being encoded.
    #[must_use]
    pub fn source_id(&self) -> &str {
        &self.run.source_id
    }

    /// The session directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.run.dir
    }

    /// A value unique to this run. Segment names must carry it: segments are
    /// served immutable, so a later run may never reuse a URL.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.run.generation
    }

    /// The first media sequence number of this run: wall-clock seconds, so a
    /// player that survives a restart never sees the sequence go backwards
    /// (segments are at least a second long).
    #[must_use]
    pub fn first_sequence(&self) -> u64 {
        self.run.generation / 1_000_000
    }

    /// This run's limits.
    #[must_use]
    pub fn limits(&self) -> &SessionLimits {
        &self.run.limits
    }

    /// Whether the worker must stop.
    #[must_use]
    pub fn cancelled(&self) -> bool {
        self.run.is_cancelled()
    }

    /// Report progress; a worker silent past the stall timeout is failed.
    pub fn beat(&self) {
        self.run
            .beat_ms
            .store(self.run.elapsed_ms(), Ordering::Release);
    }

    /// Record the encoder in use.
    pub fn set_encoder(&self, name: &str) {
        *lock(&self.run.encoder) = Some(name.to_owned());
    }

    /// Count one encoded frame.
    pub fn add_frame(&self) {
        self.run.frames.fetch_add(1, Ordering::Relaxed);
    }

    /// Count skipped output ticks.
    pub fn add_dropped(&self, ticks: u64) {
        self.run.dropped.fetch_add(ticks, Ordering::Relaxed);
    }

    /// Count encoded bytes.
    pub fn add_bytes(&self, bytes: u64) {
        self.run.bytes.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// What the manager remembers about one source.
struct Record {
    state: SessionState,
    last_error: Option<String>,
    failed_at: Option<Instant>,
    run: Option<Arc<Run>>,
    /// The run that last held this record, for its final counters.
    last_run: Option<Arc<Run>>,
}

impl Record {
    fn idle() -> Self {
        Self {
            state: SessionState::Idle,
            last_error: None,
            failed_at: None,
            run: None,
            last_run: None,
        }
    }
}

#[derive(Default)]
struct Table {
    records: HashMap<String, Record>,
    /// Workers no longer attached to a record that have not exited. They still
    /// hold an encoder, so they still count against the cap.
    abandoned: Vec<Arc<Run>>,
    supervisor: bool,
    shutdown: bool,
    generation: u64,
}

impl Table {
    fn live_sessions(&self) -> usize {
        self.records.values().filter(|r| r.run.is_some()).count() + self.abandoned.len()
    }
}

type Observer = Box<dyn Fn(&SessionSnapshot) + Send + Sync>;

struct Inner {
    root: tempfile::TempDir,
    factory: Arc<dyn SessionFactory>,
    gate: Arc<dyn PublicationGate>,
    observer: Observer,
    options: ManagerOptions,
    table: Mutex<Table>,
    wake: Condvar,
    requests: tokio::sync::Semaphore,
}

/// The outcome of asking for a source's session.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Admission {
    /// Serve from this directory.
    Ready(PathBuf),
    /// This call started the session; ask again, without `may_start`.
    Started,
    /// Starting (or still stopping); ask again.
    Pending,
    /// The session cap is reached.
    AtCapacity,
    /// The last run failed moments ago; retry shortly.
    Failed,
}

/// Owns every on-demand session. Cheap to clone.
#[derive(Clone)]
pub struct SessionManager {
    inner: Arc<Inner>,
    // Workers hold Inner but never an owner. Last router/control drop cancels
    // immediately even with a very long idle TTL.
    _owner: Arc<Owner>,
}

struct Owner(Arc<Inner>);

impl Drop for Owner {
    fn drop(&mut self) {
        self.0.cancel_all();
    }
}

impl std::fmt::Debug for SessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionManager")
            .field("root", &self.inner.root)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SessionManager {
    /// Allocate a private tree under a trusted state directory outside output mounts.
    /// The observer must not block. Each manager owns only its own new tree.
    ///
    /// # Errors
    /// Returns an error if the private directory cannot be created.
    pub fn new(
        hls_dir: &Path,
        factory: Arc<dyn SessionFactory>,
        gate: Arc<dyn PublicationGate>,
        observer: Observer,
        options: ManagerOptions,
    ) -> std::io::Result<Self> {
        let root = tempfile::Builder::new()
            .prefix(".on-demand-")
            .tempdir_in(hls_dir.canonicalize()?)?;
        let inner = Arc::new(Inner {
            root,
            factory,
            gate,
            observer,
            options,
            table: Mutex::new(Table::default()),
            wake: Condvar::new(),
            requests: tokio::sync::Semaphore::new(128),
        });
        Ok(Self {
            _owner: Arc::new(Owner(inner.clone())),
            inner,
        })
    }

    /// Admit on a blocking thread; never wait for a playlist here. The caller
    /// bounds its own wait by asking again. One request starts at most one
    /// session: after [`Admission::Started`] it passes `may_start = false`, so a
    /// source failing at once is not restarted for as long as the request waits.
    #[must_use]
    fn ensure(
        &self,
        source_id: &str,
        limits: &SessionLimits,
        peer: Option<IpAddr>,
        may_start: bool,
    ) -> Admission {
        if self.inner.published(source_id).as_ref() != Some(limits) {
            return Admission::Failed;
        }
        self.inner.ensure(source_id, limits, peer, may_start)
    }

    /// Whether `source_id` has a session that has published its playlist.
    #[must_use]
    pub fn is_ready(&self, source_id: &str) -> bool {
        self.inner.running(source_id).is_some()
    }

    /// Every known session, sorted by source id.
    #[must_use]
    pub fn sessions(&self) -> Vec<SessionSnapshot> {
        let table = lock(&self.inner.table);
        let mut list: Vec<SessionSnapshot> = table
            .records
            .iter()
            .map(|(id, record)| self.inner.snapshot(id, record))
            .collect();
        drop(table);
        list.sort_by(|a, b| a.source_id.cmp(&b.source_id));
        list
    }

    /// Workers that are alive, attached or abandoned.
    #[must_use]
    pub fn live_sessions(&self) -> usize {
        lock(&self.inner.table).live_sessions()
    }

    /// Stop everything and wait up to `timeout` for workers to leave, removing
    /// their files. Later requests are refused.
    pub fn shutdown(&self, timeout: Duration) {
        self.inner.cancel_all();
        let started = Instant::now();
        let mut table = lock(&self.inner.table);
        while table.live_sessions() > 0 || table.supervisor {
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                break;
            }
            let (next, _) = self
                .inner
                .wake
                .wait_timeout(table, left)
                .unwrap_or_else(PoisonError::into_inner);
            table = next;
        }
    }
}

impl Inner {
    fn cancel_all(&self) {
        let mut table = lock(&self.table);
        table.shutdown = true;
        for record in table.records.values() {
            if let Some(run) = &record.run {
                run.request_cancel();
            }
        }
        self.wake.notify_all();
    }

    fn published(&self, id: &str) -> Option<SessionLimits> {
        catch_unwind(AssertUnwindSafe(|| self.gate.check(id)))
            .ok()
            .flatten()
    }

    fn notify(&self, snapshot: &SessionSnapshot) {
        if catch_unwind(AssertUnwindSafe(|| (self.observer)(snapshot))).is_err() {
            tracing::warn!("on-demand observer panicked");
        }
    }

    fn snapshot(&self, source_id: &str, record: &Record) -> SessionSnapshot {
        let run = record.run.as_ref().or(record.last_run.as_ref());
        let requested = run
            .map(|r| r.last_request_unix.load(Ordering::Acquire))
            .filter(|unix| *unix != 0)
            .and_then(|unix| i64::try_from(unix).ok());
        SessionSnapshot {
            source_id: source_id.to_owned(),
            state: record.state,
            last_error: record.last_error.clone(),
            viewers: record
                .run
                .as_ref()
                .map_or(0, |r| r.viewer_count(self.options.viewer_window)),
            last_request_unix: requested,
            encoder: run.and_then(|r| lock(&r.encoder).clone()),
            frames_encoded: run.map_or(0, |r| r.frames.load(Ordering::Relaxed)),
            frames_dropped: run.map_or(0, |r| r.dropped.load(Ordering::Relaxed)),
            bytes: run.map_or(0, |r| r.bytes.load(Ordering::Relaxed)),
        }
    }

    fn running(&self, source_id: &str) -> Option<Arc<Run>> {
        let table = lock(&self.table);
        let run = table.records.get(source_id)?.run.as_ref()?;
        (run.ready.load(Ordering::Acquire) && !run.is_cancelled()).then(|| Arc::clone(run))
    }

    /// Mark `run` ready if its playlist exists. The stat runs outside the lock.
    fn observe_ready(self: &Arc<Self>, run: &Arc<Run>) -> bool {
        if run.ready.load(Ordering::Acquire) {
            return true;
        }
        if !run.dir.join(PLAYLIST).is_file() {
            return false;
        }
        run.ready.store(true, Ordering::Release);
        let snapshot = {
            let mut table = lock(&self.table);
            let Some(record) = table.records.get_mut(&run.source_id) else {
                return true;
            };
            let current = record
                .run
                .as_ref()
                .is_some_and(|attached| Arc::ptr_eq(attached, run));
            if !current || record.state != SessionState::Starting {
                return true;
            }
            record.state = SessionState::Running;
            record.last_error = None;
            record.failed_at = None;
            self.snapshot(&run.source_id, record)
        };
        self.notify(&snapshot);
        true
    }

    fn ensure(
        self: &Arc<Self>,
        source_id: &str,
        limits: &SessionLimits,
        peer: Option<IpAddr>,
        may_start: bool,
    ) -> Admission {
        let window = self.options.viewer_window;
        let attached = {
            let table = lock(&self.table);
            table
                .records
                .get(source_id)
                .and_then(|record| record.run.clone())
        };
        if let Some(run) = attached {
            if run.is_cancelled() || run.limits != *limits {
                return Admission::Pending;
            }
            run.touch(peer, window);
            return if self.observe_ready(&run) {
                Admission::Ready(run.dir.clone())
            } else {
                Admission::Pending
            };
        }
        if may_start {
            self.start(source_id, limits, peer)
        } else {
            Admission::Failed
        }
    }

    fn start(
        self: &Arc<Self>,
        source_id: &str,
        limits: &SessionLimits,
        peer: Option<IpAddr>,
    ) -> Admission {
        let (run, snapshot) = {
            let mut table = lock(&self.table);
            if table.shutdown || table.abandoned.iter().any(|r| r.source_id == source_id) {
                return Admission::AtCapacity;
            }
            // Another request may have won the race for this source.
            if table
                .records
                .get(source_id)
                .is_some_and(|record| record.run.is_some())
            {
                return Admission::Pending;
            }
            let recently_failed = table
                .records
                .get(source_id)
                .and_then(|record| record.failed_at)
                .is_some_and(|at| at.elapsed() < self.options.restart_backoff);
            if recently_failed {
                return Admission::Failed;
            }
            if table.live_sessions() >= limits.max_sessions.min(MAX_RECORDS) {
                return Admission::AtCapacity;
            }
            // Status rows are a convenience: drop stopped ones, never refuse a viewer.
            if table.records.len() >= MAX_RECORDS {
                table.records.retain(|_, record| record.run.is_some());
            }
            let unix_us = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(0));
            // Unique across restarts of this process and within one millisecond.
            let Some(next) = table.generation.checked_add(1) else {
                return Admission::Failed;
            };
            let generation = unix_us.max(next);
            table.generation = generation;
            let run = Arc::new(Run {
                source_id: source_id.to_owned(),
                generation,
                // The directory is named by generation, never by the source id.
                dir: self.root.path().join(format!("s{generation}")),
                limits: limits.clone(),
                cancel: AtomicBool::new(false),
                finished: AtomicBool::new(false),
                ready: AtomicBool::new(false),
                started: Instant::now(),
                beat_ms: AtomicU64::new(0),
                last_request_ms: AtomicU64::new(0),
                last_request_unix: AtomicU64::new(0),
                cancelled_ms: AtomicU64::new(0),
                frames: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                bytes: AtomicU64::new(0),
                encoder: Mutex::new(None),
                viewers: Mutex::new(HashMap::new()),
            });
            run.touch(peer, self.options.viewer_window);
            let record = table
                .records
                .entry(source_id.to_owned())
                .or_insert_with(Record::idle);
            record.state = SessionState::Starting;
            record.run = Some(Arc::clone(&run));
            record.last_run = None;
            record.failed_at = None;
            record.last_error = None;
            let snapshot = self.snapshot(source_id, record);
            if !table.supervisor {
                if !self.spawn_supervisor() {
                    table.records.remove(source_id);
                    return Admission::Failed;
                }
                table.supervisor = true;
            }
            drop(table);
            (run, snapshot)
        };
        self.notify(&snapshot);
        self.spawn_worker(&run);
        Admission::Started
    }

    fn spawn_supervisor(self: &Arc<Self>) -> bool {
        let weak = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("on-demand-supervisor".to_owned())
            .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
                supervise(&weak);
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "could not start the on-demand supervisor");
            return false;
        }
        true
    }

    fn spawn_worker(self: &Arc<Self>, run: &Arc<Run>) {
        let inner = Arc::clone(self);
        let worker = Arc::clone(run);
        let spawned = std::thread::Builder::new()
            .name("on-demand-session".to_owned())
            .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
                let handle = SessionHandle {
                    run: Arc::clone(&worker),
                };
                let result = std::fs::create_dir(&worker.dir)
                    .map_err(|e| format!("cannot create the session directory: {e}"))
                    .and_then(|()| {
                        catch_unwind(AssertUnwindSafe(|| {
                            if handle.cancelled()
                                || inner.published(handle.source_id()).as_ref()
                                    != Some(handle.limits())
                            {
                                return Err("publication changed before worker startup".to_owned());
                            }
                            inner.factory.run(&handle)
                        }))
                        .unwrap_or_else(|_| Err("the session worker panicked".to_owned()))
                    });
                inner.worker_exited(&worker, result.err());
            });
        if let Err(error) = spawned {
            self.worker_exited(
                run,
                Some(format!("cannot start the session thread: {error}")),
            );
        }
    }

    /// A worker left, normally or not. Removes its files and frees its slot.
    fn worker_exited(self: &Arc<Self>, run: &Arc<Run>, error: Option<String>) {
        if let Err(error) = std::fs::remove_dir_all(&run.dir) {
            if error.kind() != std::io::ErrorKind::NotFound {
                // Do not keep admitting new disk usage when cleanup is broken.
                tracing::error!(%error, "cannot retire source HLS files; disabling admission");
                lock(&self.table).shutdown = true;
            }
        }
        run.finished.store(true, Ordering::Release);
        let snapshot = {
            let mut table = lock(&self.table);
            table.abandoned.retain(|other| !Arc::ptr_eq(other, run));
            let snapshot = table.records.get_mut(&run.source_id).and_then(|record| {
                let attached = record
                    .run
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, run));
                if !attached {
                    return None;
                }
                record.run = None;
                record.last_run = Some(Arc::clone(run));
                // A failure the supervisor already recorded (a cancel with a
                // reason) survives the worker's clean exit.
                if let Some(error) = error.filter(|_| !run.is_cancelled()) {
                    tracing::warn!(source = %run.source_id, %error, "on-demand session failed");
                    record.state = SessionState::Failed;
                    record.last_error = Some(error);
                    record.failed_at = Some(Instant::now());
                } else if record.failed_at.is_some() && record.last_error.is_some() {
                    record.state = SessionState::Failed;
                } else {
                    record.state = SessionState::Idle;
                }
                Some(self.snapshot(&run.source_id, record))
            });
            self.wake.notify_all();
            snapshot
        };
        if let Some(snapshot) = snapshot {
            self.notify(&snapshot);
        }
    }

    /// Record a failure and tell the worker to stop.
    fn fail(self: &Arc<Self>, run: &Arc<Run>, reason: &str) {
        tracing::warn!(source = %run.source_id, reason, "stopping on-demand session");
        let snapshot = {
            let mut table = lock(&self.table);
            table
                .records
                .get_mut(&run.source_id)
                .filter(|r| r.run.as_ref().is_some_and(|a| Arc::ptr_eq(a, run)))
                .map(|record| {
                    record.state = SessionState::Stopping;
                    record.last_error = Some(reason.to_owned());
                    record.failed_at = Some(Instant::now());
                    self.snapshot(&run.source_id, record)
                })
        };
        run.request_cancel();
        if let Some(snapshot) = snapshot {
            self.notify(&snapshot);
        }
    }

    /// Ask a healthy session to stop.
    fn stop(self: &Arc<Self>, run: &Arc<Run>) {
        run.request_cancel();
        let snapshot = {
            let mut table = lock(&self.table);
            table
                .records
                .get_mut(&run.source_id)
                .filter(|r| r.run.as_ref().is_some_and(|a| Arc::ptr_eq(a, run)))
                .map(|record| {
                    record.state = SessionState::Stopping;
                    self.snapshot(&run.source_id, record)
                })
        };
        if let Some(snapshot) = snapshot {
            self.notify(&snapshot);
        }
    }

    /// Give up on a worker that will not exit: detach it, delete its files and
    /// keep its source and capacity slot reserved until it really leaves.
    fn abandon(self: &Arc<Self>, run: &Arc<Run>, reason: &str) {
        tracing::error!(source = %run.source_id, reason, "abandoning on-demand worker");
        run.request_cancel();
        // Remove only this run's private subtree before reporting abandonment.
        // A late worker exit repeats cleanup if the worker wrote again.
        let _ = std::fs::remove_dir_all(&run.dir);
        let snapshot = {
            let mut table = lock(&self.table);
            if run.is_finished() {
                return;
            }
            table.abandoned.push(Arc::clone(run));
            table
                .records
                .get_mut(&run.source_id)
                .filter(|r| r.run.as_ref().is_some_and(|a| Arc::ptr_eq(a, run)))
                .map(|record| {
                    record.run = None;
                    record.last_run = Some(Arc::clone(run));
                    record.state = SessionState::Failed;
                    record.last_error.get_or_insert_with(|| reason.to_owned());
                    record.failed_at = Some(Instant::now());
                    self.snapshot(&run.source_id, record)
                })
        };
        if let Some(snapshot) = snapshot {
            self.notify(&snapshot);
        }
    }

    /// One supervision pass over `run`. All file and gate work happens here,
    /// with no lock held.
    fn inspect(self: &Arc<Self>, run: &Arc<Run>) {
        if run.is_finished() {
            return;
        }
        if run.is_cancelled() {
            let stopping = run.since(&run.cancelled_ms);
            if stopping >= self.options.stop_timeout {
                self.abandon(run, "the session worker did not stop");
            }
            return;
        }
        self.observe_ready(run);
        if run.since(&run.beat_ms) >= self.options.stall_timeout {
            self.fail(run, "the session stalled");
            self.abandon(run, "the session stalled");
        } else if self.published(&run.source_id).as_ref() != Some(&run.limits)
            || run.since(&run.last_request_ms) >= run.limits.idle_timeout
        {
            // Unpublished, or nobody is watching.
            self.stop(run);
        } else if dir_bytes(&run.dir) > run.limits.max_session_bytes {
            self.fail(run, "the session exceeded its disk bound");
        }
    }
}

/// Bytes of the regular files directly in `dir`.
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(std::fs::Metadata::is_file)
        .map(|meta| meta.len())
        .fold(0, u64::saturating_add)
}

/// Forget stopped sessions of sources no longer published, bounding status.
/// The gate may block, so it runs with no lock held.
fn prune_unpublished(inner: &Inner) {
    let stopped: Vec<String> = lock(&inner.table)
        .records
        .iter()
        .filter(|(_, record)| record.run.is_none())
        .map(|(id, _)| id.clone())
        .collect();
    let gone: Vec<String> = stopped
        .into_iter()
        .filter(|id| inner.published(id).is_none())
        .collect();
    let mut table = lock(&inner.table);
    for id in &gone {
        if table.records.get(id).is_some_and(|r| r.run.is_none()) {
            table.records.remove(id);
        }
    }
}

/// The supervisor: lives only while a session does, holding the manager weakly
/// so a dropped manager never keeps a thread alive.
fn supervise(inner: &Weak<Inner>) {
    loop {
        let Some(strong) = inner.upgrade() else {
            return;
        };
        let runs: Vec<Arc<Run>> = lock(&strong.table)
            .records
            .values()
            .filter_map(|record| record.run.clone())
            .collect();
        for run in &runs {
            strong.inspect(run);
        }
        prune_unpublished(&strong);
        let table = lock(&strong.table);
        if table.live_sessions() == 0 {
            // Decided under the lock `start` takes: a new session either sees
            // this flag cleared and spawns a supervisor, or keeps this one.
            let mut table = table;
            table.supervisor = false;
            strong.wake.notify_all();
            return;
        }
        let poll = strong.options.poll;
        let _ = strong
            .wake
            .wait_timeout(table, poll)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

/// The state behind [`router`].
#[derive(Clone)]
struct Delivery {
    manager: SessionManager,
}

/// A retryable refusal. Never cached, and it says nothing about why operators
/// would care: the reason is in the session API.
fn refuse(reason: &'static str, retry_after: u32) -> Response {
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, reason).into_response();
    let headers = response.headers_mut();
    headers.insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The one answer for "not served": identical for an unknown id, an unpublished
/// id and a disabled publication, so it cannot reveal which of them it was.
fn not_served() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// Whether `name` is a media segment. Segments carry their run's generation, so
/// nothing else in a session directory is delivery surface.
fn is_segment(name: &str) -> bool {
    name.len() <= 64
        // Lower case only: the sink names them so, and the file server maps
        // the content type from the extension as written.
        && name.rsplit_once('.').is_some_and(|(_, ext)| ext == "ts")
        && name.strip_prefix(SEGMENT_PREFIX).and_then(|s| s.strip_suffix(".ts")).is_some_and(|s| {
            s.split_once('-').is_some_and(|(generation, index)| [generation,index].iter().all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())))
        })
        && !name.contains(['/', '\\', '\0'])
}

/// Open off-runtime, then recheck publication and the exact attached run before
/// releasing any bytes. A cancelled run or a replacement cannot inherit a wait.
async fn serve_session_file(
    manager: &SessionManager,
    id: &str,
    limits: &SessionLimits,
    dir: PathBuf,
    file: &str,
    method: Method,
    headers: axum::http::HeaderMap,
) -> Response {
    let response = serve_file(dir.clone(), file, method, headers).await;
    if gate_check(manager, id).await.as_ref() != Some(limits)
        || !manager
            .inner
            .running(id)
            .is_some_and(|run| run.dir == dir && run.limits == *limits)
    {
        return not_served();
    }
    response
}

async fn gate_check(manager: &SessionManager, source_id: &str) -> Option<SessionLimits> {
    let gate = Arc::clone(&manager.inner.gate);
    let id = source_id.to_owned();
    tokio::task::spawn_blocking(move || gate.check(&id))
        .await
        .ok()
        .flatten()
}

async fn serve(
    State(delivery): State<Delivery>,
    UrlPath((source_id, file)): UrlPath<(String, String)>,
    request: Request,
) -> Response {
    let manager = &delivery.manager;
    let Ok(_permit) = manager.inner.requests.try_acquire() else {
        return refuse("delivery busy\n", RETRY_STARTING_SECS);
    };
    if source_id.len() > 256 || (file != PLAYLIST && !is_segment(&file)) {
        return not_served();
    }
    let Some(limits) = gate_check(manager, &source_id).await else {
        return not_served();
    };
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let method = request.method().clone();
    let headers = request.headers().clone();
    if file != PLAYLIST || method == Method::HEAD {
        // Probes and stale/missing segment requests cannot buy more lifetime.
        if let Some(run) = manager
            .inner
            .running(&source_id)
            .filter(|run| run.limits == limits)
        {
            if file != PLAYLIST && !file.starts_with(&format!("g{}-", run.generation)) {
                return not_served();
            }
            let response = serve_session_file(
                manager,
                &source_id,
                &limits,
                run.dir.clone(),
                &file,
                method.clone(),
                headers,
            )
            .await;
            if method == Method::GET && response.status().is_success() {
                run.touch(peer, manager.inner.options.viewer_window);
            }
            return response;
        }
        if file != PLAYLIST {
            return not_served();
        }
        let mut response = StatusCode::OK.into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
        return response;
    }
    let wait = limits.first_segment_timeout.min(Duration::from_secs(30));
    tokio::time::timeout(wait, async {
        let mut may_start = true;
        loop {
            // `ensure` does a stat and maybe a thread spawn: keep it off the runtime.
            let (inner, id, wanted) = (manager.clone(), source_id.clone(), limits.clone());
            let admission =
                tokio::task::spawn_blocking(move || inner.ensure(&id, &wanted, peer, may_start))
                    .await
                    .unwrap_or(Admission::Failed);
            if gate_check(manager, &source_id).await.as_ref() != Some(&limits) {
                return not_served();
            }
            match admission {
                Admission::Ready(dir) => {
                    return serve_session_file(
                        manager, &source_id, &limits, dir, PLAYLIST, method, headers,
                    )
                    .await;
                }
                Admission::AtCapacity => {
                    return refuse("on-demand session limit reached\n", RETRY_CAPACITY_SECS);
                }
                Admission::Failed => {
                    return refuse("on-demand session failed; retry\n", RETRY_STARTING_SECS);
                }
                Admission::Started | Admission::Pending => may_start = false,
            }
            tokio::time::sleep(READY_POLL.min(wait / 4)).await;
        }
    })
    .await
    .unwrap_or_else(|_| refuse("on-demand session is starting\n", RETRY_STARTING_SECS))
}

/// The public delivery router, to nest at `/hls/source`.
pub fn router(manager: SessionManager) -> Router {
    with_hls_cors(
        Router::new()
            .route("/{source}/{file}", get(serve))
            .fallback(|| async { not_served() })
            .with_state(Delivery { manager }),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::AtomicUsize;

    use axum::body::{to_bytes, Body};
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    use super::*;

    /// A published set with shared, editable limits.
    #[derive(Default)]
    struct Gate {
        published: Mutex<HashSet<String>>,
        limits: Mutex<SessionLimits>,
    }

    impl Gate {
        fn with(ids: &[&str], limits: SessionLimits) -> Arc<Self> {
            Arc::new(Self {
                published: Mutex::new(ids.iter().map(|id| (*id).to_owned()).collect()),
                limits: Mutex::new(limits),
            })
        }
    }

    impl PublicationGate for Gate {
        fn check(&self, source_id: &str) -> Option<SessionLimits> {
            lock(&self.published)
                .contains(source_id)
                .then(|| lock(&self.limits).clone())
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Behaviour {
        Healthy,
        NeverPublishes,
        Fails,
        Panics,
        /// Ignores cancellation and never beats, until released.
        Stuck,
        Bloats,
    }

    struct Fake {
        behaviour: Mutex<Behaviour>,
        started: AtomicUsize,
        release: AtomicBool,
    }

    impl Fake {
        fn new(behaviour: Behaviour) -> Arc<Self> {
            Arc::new(Self {
                behaviour: Mutex::new(behaviour),
                started: AtomicUsize::new(0),
                release: AtomicBool::new(false),
            })
        }
    }

    impl SessionFactory for Fake {
        fn run(&self, session: &SessionHandle) -> Result<(), String> {
            self.started.fetch_add(1, Ordering::SeqCst);
            let behaviour = *lock(&self.behaviour);
            match behaviour {
                Behaviour::Fails => return Err("encoder exploded".to_owned()),
                Behaviour::Panics => panic!("boom"),
                Behaviour::Stuck => {
                    while !self.release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    return Ok(());
                }
                _ => {}
            }
            if behaviour != Behaviour::NeverPublishes {
                std::fs::write(session.dir().join(PLAYLIST), "#EXTM3U\n").unwrap();
                std::fs::write(
                    session
                        .dir()
                        .join(format!("g{}-0.ts", session.generation())),
                    b"media",
                )
                .unwrap();
            }
            if behaviour == Behaviour::Bloats {
                std::fs::write(session.dir().join("g1-1.ts"), vec![0u8; 4096]).unwrap();
            }
            session.set_encoder("fake");
            while !session.cancelled() {
                session.beat();
                session.add_frame();
                session.add_bytes(10);
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        }
    }

    /// Quick to poll and restart, but patient: a healthy worker on a busy machine
    /// can go a long time between beats, and that must not look like a stall.
    fn fast() -> ManagerOptions {
        ManagerOptions {
            poll: Duration::from_millis(5),
            stall_timeout: Duration::from_secs(10),
            stop_timeout: Duration::from_secs(10),
            restart_backoff: Duration::from_millis(20),
            viewer_window: Duration::from_secs(30),
        }
    }

    fn limits() -> SessionLimits {
        SessionLimits {
            idle_timeout: Duration::from_secs(30),
            first_segment_timeout: Duration::from_secs(10),
            ..SessionLimits::default()
        }
    }

    type Events = Arc<Mutex<Vec<(String, SessionState)>>>;

    fn manager(dir: &Path, factory: Arc<Fake>, gate: Arc<Gate>) -> (SessionManager, Events) {
        manager_with(dir, factory, gate, fast())
    }

    fn manager_with(
        dir: &Path,
        factory: Arc<Fake>,
        gate: Arc<Gate>,
        options: ManagerOptions,
    ) -> (SessionManager, Events) {
        let events: Events = Arc::default();
        let sink = Arc::clone(&events);
        let manager = SessionManager::new(
            dir,
            factory,
            gate,
            Box::new(move |snapshot| {
                lock(&sink).push((snapshot.source_id.clone(), snapshot.state));
            }),
            options,
        )
        .unwrap();
        (manager, events)
    }

    fn segment_uri(manager: &SessionManager) -> String {
        format!(
            "/clock/g{}-0.ts",
            manager.inner.running("clock").unwrap().generation
        )
    }

    async fn get(router: &Router, uri: &str) -> Response {
        router
            .clone()
            .oneshot(HttpRequest::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..600 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting: {what}");
    }

    fn state_of(manager: &SessionManager, id: &str) -> Option<SessionState> {
        manager
            .sessions()
            .into_iter()
            .find(|s| s.source_id == id)
            .map(|s| s.state)
    }

    fn sessions_on_disk(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(ON_DEMAND_DIR))
            .map(|e| std::fs::read_dir(e.path()).unwrap().count())
            .sum()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn first_playlist_request_starts_a_session_and_serves_media() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::Healthy);
        let gate = Gate::with(&["clock"], limits());
        let (manager, events) = manager(dir.path(), Arc::clone(&factory), gate);
        assert_eq!(manager.live_sessions(), 0, "nothing runs before a request");
        let router = router(manager.clone());

        // A segment fetch alone never starts an encode.
        let early = get(&router, "/clock/g1-0.ts").await;
        assert_eq!(early.status(), StatusCode::NOT_FOUND);
        assert_eq!(factory.started.load(Ordering::SeqCst), 0);

        let playlist = get(&router, "/clock/index.m3u8").await;
        assert_eq!(playlist.status(), StatusCode::OK);
        assert_eq!(
            playlist.headers()[header::CONTENT_TYPE],
            "application/vnd.apple.mpegurl"
        );
        let body = to_bytes(playlist.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"#EXTM3U\n");
        let segment = get(&router, &segment_uri(&manager)).await;
        assert_eq!(segment.status(), StatusCode::OK);

        // A second viewer joins; it does not start a second encode.
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        assert_eq!(factory.started.load(Ordering::SeqCst), 1);
        let snapshot = &manager.sessions()[0];
        assert_eq!(snapshot.state, SessionState::Running);
        assert_eq!(snapshot.encoder.as_deref(), Some("fake"));
        assert!(snapshot.last_request_unix.is_some());
        assert!(lock(&events).contains(&("clock".to_owned(), SessionState::Starting)));
        assert!(lock(&events).contains(&("clock".to_owned(), SessionState::Running)));
        manager.shutdown(Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unpublished_ids_are_indistinguishable_from_unknown_ones() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::Healthy);
        // `hidden` exists as a source but is not published; `nope` does not exist.
        let gate = Gate::with(&["clock"], limits());
        let (manager, _) = manager(dir.path(), Arc::clone(&factory), gate);
        let router = router(manager.clone());
        for uri in [
            "/hidden/index.m3u8",
            "/nope/index.m3u8",
            "/hidden/g1-0.ts",
            "/nope/g1-0.ts",
            "/hidden",
            "/",
        ] {
            let response = get(&router, uri).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert!(!response.headers().contains_key(header::RETRY_AFTER));
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert!(body.is_empty(), "{uri}");
        }
        assert_eq!(factory.started.load(Ordering::SeqCst), 0);
        assert_eq!(manager.sessions(), Vec::new());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unpublishing_stops_the_session_and_removes_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Gate::with(&["clock"], limits());
        let (manager, _) = manager(dir.path(), Fake::new(Behaviour::Healthy), Arc::clone(&gate));
        let router = router(manager.clone());
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        let previous = segment_uri(&manager);
        lock(&gate.published).clear();
        assert_eq!(
            get(&router, &previous).await.status(),
            StatusCode::NOT_FOUND
        );
        wait_until("session stopped", || manager.live_sessions() == 0).await;
        assert_eq!(sessions_on_disk(dir.path()), 0);
        wait_until("record forgotten", || manager.sessions().is_empty()).await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_symlinked_hls_directory_still_serves() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (manager, _) = manager(
            &link,
            Fake::new(Behaviour::Healthy),
            Gate::with(&["clock"], limits()),
        );
        let router = router(manager.clone());
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            get(&router, &segment_uri(&manager)).await.status(),
            StatusCode::OK
        );
        manager.shutdown(Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn head_probe_does_not_start_an_encode() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::Healthy);
        let (manager, _) = manager(
            dir.path(),
            Arc::clone(&factory),
            Gate::with(&["clock"], limits()),
        );
        let response = router(manager)
            .oneshot(
                HttpRequest::head("/clock/index.m3u8")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(factory.started.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn first_request_wait_is_bounded_and_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = SessionLimits {
            first_segment_timeout: Duration::from_millis(80),
            ..limits()
        };
        let (manager, _) = manager(
            dir.path(),
            Fake::new(Behaviour::NeverPublishes),
            Gate::with(&["clock"], wanted),
        );
        let router = router(manager.clone());
        let started = Instant::now();
        let response = get(&router, "/clock/index.m3u8").await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()[header::RETRY_AFTER],
            RETRY_STARTING_SECS.to_string()
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(state_of(&manager, "clock"), Some(SessionState::Starting));
        manager.shutdown(Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_session_stops_and_restarts_on_the_next_request() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::Healthy);
        let wanted = SessionLimits {
            idle_timeout: Duration::from_millis(200),
            ..limits()
        };
        let (manager, events) = manager(
            dir.path(),
            Arc::clone(&factory),
            Gate::with(&["clock"], wanted),
        );
        let router = router(manager.clone());
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        // Segment requests alone keep it alive.
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert_eq!(
                get(&router, &segment_uri(&manager)).await.status(),
                StatusCode::OK
            );
        }
        assert_eq!(state_of(&manager, "clock"), Some(SessionState::Running));
        wait_until("idle stop", || manager.live_sessions() == 0).await;
        assert_eq!(state_of(&manager, "clock"), Some(SessionState::Idle));
        assert_eq!(sessions_on_disk(dir.path()), 0);
        assert!(lock(&events).contains(&("clock".to_owned(), SessionState::Idle)));
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        assert_eq!(factory.started.load(Ordering::SeqCst), 2);
        manager.shutdown(Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_request_starts_a_failing_source_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::Fails);
        let (manager, _) = manager(
            dir.path(),
            Arc::clone(&factory),
            Gate::with(&["clock"], limits()),
        );
        let response = get(&router(manager), "/clock/index.m3u8").await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(factory.started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_playlist_and_generation_segments_are_served() {
        let dir = tempfile::tempdir().unwrap();
        let (manager, _) = manager(
            dir.path(),
            Fake::new(Behaviour::Healthy),
            Gate::with(&["clock"], limits()),
        );
        let router = router(manager.clone());
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        for uri in [
            "/clock/g1-0.ts",
            "/clock/gjunk.ts",
            "/clock/master.m3u8",
            "/clock/video-0.ts",
            "/clock/..%2F..%2Fsecret.ts",
            "/clock/g..%2Fother.ts",
        ] {
            assert_eq!(
                get(&router, uri).await.status(),
                StatusCode::NOT_FOUND,
                "{uri}"
            );
        }
        manager.shutdown(Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn over_the_cap_is_refused_not_queued() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::Healthy);
        let wanted = SessionLimits {
            max_sessions: 2,
            ..limits()
        };
        let (manager, _) = manager(
            dir.path(),
            Arc::clone(&factory),
            Gate::with(&["a", "b", "c"], wanted),
        );
        let router = router(manager.clone());
        assert_eq!(get(&router, "/a/index.m3u8").await.status(), StatusCode::OK);
        assert_eq!(get(&router, "/b/index.m3u8").await.status(), StatusCode::OK);
        let refused = get(&router, "/c/index.m3u8").await;
        assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            refused.headers()[header::RETRY_AFTER],
            RETRY_CAPACITY_SECS.to_string()
        );
        let body = to_bytes(refused.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"on-demand session limit reached\n");
        assert_eq!(factory.started.load(Ordering::SeqCst), 2);
        // A viewer of a running session is not refused at the cap.
        assert_eq!(get(&router, "/a/index.m3u8").await.status(), StatusCode::OK);
        manager.shutdown(Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failure_is_reported_and_the_next_request_restarts() {
        for behaviour in [Behaviour::Fails, Behaviour::Panics] {
            let dir = tempfile::tempdir().unwrap();
            let factory = Fake::new(behaviour);
            let (manager, events) = manager(
                dir.path(),
                Arc::clone(&factory),
                Gate::with(&["clock"], limits()),
            );
            let router = router(manager.clone());
            let response = get(&router, "/clock/index.m3u8").await;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert!(!String::from_utf8_lossy(&body).contains("exploded"));
            let snapshot = manager.sessions().remove(0);
            assert_eq!(snapshot.state, SessionState::Failed);
            assert!(snapshot.last_error.is_some());
            assert!(lock(&events).contains(&("clock".to_owned(), SessionState::Failed)));
            assert_eq!(sessions_on_disk(dir.path()), 0);

            *lock(&factory.behaviour) = Behaviour::Healthy;
            tokio::time::sleep(fast().restart_backoff * 2).await;
            assert_eq!(
                get(&router, "/clock/index.m3u8").await.status(),
                StatusCode::OK
            );
            let snapshot = manager.sessions().remove(0);
            assert_eq!(snapshot.state, SessionState::Running);
            assert_eq!(snapshot.last_error, None);
            manager.shutdown(Duration::from_secs(2));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stuck_worker_is_abandoned_but_keeps_its_capacity_slot() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::Stuck);
        let wanted = SessionLimits {
            max_sessions: 1,
            ..limits()
        };
        let options = ManagerOptions {
            stall_timeout: Duration::from_millis(500),
            stop_timeout: Duration::from_millis(40),
            ..fast()
        };
        let (manager, _) = manager_with(
            dir.path(),
            Arc::clone(&factory),
            Gate::with(&["clock"], wanted),
            options,
        );
        let router = router(manager.clone());
        let _ = get(&router, "/clock/index.m3u8").await;
        wait_until("stall detected", || {
            state_of(&manager, "clock") == Some(SessionState::Failed)
        })
        .await;
        assert_eq!(
            manager.sessions()[0].last_error.as_deref(),
            Some("the session stalled")
        );
        assert_eq!(sessions_on_disk(dir.path()), 0);
        // Still holding an encoder: no second one may start beside it.
        assert_eq!(manager.live_sessions(), 1);
        tokio::time::sleep(fast().restart_backoff * 2).await;
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(factory.started.load(Ordering::SeqCst), 1);

        // Once the worker really leaves, the slot frees and a restart works.
        *lock(&factory.behaviour) = Behaviour::Healthy;
        factory.release.store(true, Ordering::SeqCst);
        wait_until("abandoned worker left", || manager.live_sessions() == 0).await;
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        manager.shutdown(Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_over_its_disk_bound_fails_and_its_files_go() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = SessionLimits {
            max_session_bytes: 1024,
            ..limits()
        };
        let (manager, _) = manager(
            dir.path(),
            Fake::new(Behaviour::Bloats),
            Gate::with(&["clock"], wanted),
        );
        let _ = get(&router(manager.clone()), "/clock/index.m3u8").await;
        wait_until("disk bound failure", || {
            state_of(&manager, "clock") == Some(SessionState::Failed)
                && manager.live_sessions() == 0
        })
        .await;
        assert_eq!(
            manager.sessions()[0].last_error.as_deref(),
            Some("the session exceeded its disk bound")
        );
        assert_eq!(sessions_on_disk(dir.path()), 0);
    }

    #[test]
    fn startup_preserves_unowned_files_including_old_session_names() {
        let dir = tempfile::tempdir().unwrap();
        let leftover = dir.path().join(ON_DEMAND_DIR).join("s1");
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join("g1-0.ts"), b"old").unwrap();
        std::fs::write(dir.path().join("program.m3u8"), b"#EXTM3U").unwrap();
        let _manager = manager(
            dir.path(),
            Fake::new(Behaviour::Healthy),
            Gate::with(&[], limits()),
        );
        assert_eq!(std::fs::read(leftover.join("g1-0.ts")).unwrap(), b"old");
        assert!(dir.path().join("program.m3u8").exists());
    }

    #[cfg(unix)]
    #[test]
    fn startup_does_not_follow_a_planted_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        std::fs::write(victim.path().join("keep"), b"x").unwrap();
        std::os::unix::fs::symlink(victim.path(), dir.path().join(ON_DEMAND_DIR)).unwrap();
        let _manager = manager(
            dir.path(),
            Fake::new(Behaviour::Healthy),
            Gate::with(&[], limits()),
        );
        assert!(victim.path().join("keep").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_files_are_not_reachable_through_an_output_mount() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join(ON_DEMAND_DIR).join("s1");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("g1-0.ts"), b"secret").unwrap();
        let mount = crate::hls::http::hls_router(dir.path());
        let response = get(&mount, "/.on-demand/s1/g1-0.ts").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn public_mount_refuses_randomized_session_trees_and_resolved_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let (manager, _) = manager(
            dir.path(),
            Fake::new(Behaviour::Healthy),
            Gate::with(&[], limits()),
        );
        let private = manager.inner.root.path();
        let name = private.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".on-demand-"));
        std::fs::write(private.join("g7-1.ts"), b"private").unwrap();
        std::fs::write(dir.path().join("g7-1.ts"), b"public").unwrap();
        let mount = crate::hls::http::hls_router(dir.path());
        assert_eq!(get(&mount, "/g7-1.ts").await.status(), StatusCode::OK);
        assert_eq!(
            get(&mount, &format!("/{name}/g7-1.ts")).await.status(),
            StatusCode::NOT_FOUND
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(private, dir.path().join("alias")).unwrap();
            std::os::unix::fs::symlink(private.join("g7-1.ts"), dir.path().join("alias.ts"))
                .unwrap();
            for path in ["/alias/g7-1.ts", "/alias.ts"] {
                assert_eq!(
                    get(&mount, path).await.status(),
                    StatusCode::NOT_FOUND,
                    "{path}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_thread_outlives_the_last_session() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = SessionLimits {
            idle_timeout: Duration::from_millis(150),
            ..limits()
        };
        let (manager, _) = manager(
            dir.path(),
            Fake::new(Behaviour::Healthy),
            Gate::with(&["clock"], wanted),
        );
        let router = router(manager.clone());
        assert_eq!(
            get(&router, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        wait_until("supervisor exit", || !lock(&manager.inner.table).supervisor).await;
        assert_eq!(manager.live_sessions(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn revoke_during_first_playlist_wait_never_serves_or_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::NeverPublishes);
        let gate = Gate::with(&["clock"], limits());
        let (manager, _) = manager(dir.path(), factory.clone(), gate.clone());
        let route = router(manager.clone());
        let task = tokio::spawn(async move { get(&route, "/clock/index.m3u8").await });
        wait_until("worker", || factory.started.load(Ordering::SeqCst) == 1).await;
        lock(&gate.limits).publication += 1;
        assert_eq!(task.await.unwrap().status(), StatusCode::NOT_FOUND);
        wait_until("revoked generation drained", || {
            manager.live_sessions() == 0
        })
        .await;
        assert_eq!(factory.started.load(Ordering::SeqCst), 1);
        assert_eq!(sessions_on_disk(dir.path()), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn playlist_burst_shares_one_worker_and_shutdown_refuses_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let factory = Fake::new(Behaviour::Healthy);
        let (manager, _) = manager(
            dir.path(),
            factory.clone(),
            Gate::with(&["clock"], limits()),
        );
        let route = router(manager.clone());
        let mut tasks = Vec::new();
        for _ in 0..32 {
            let clone = route.clone();
            tasks.push(tokio::spawn(async move {
                get(&clone, "/clock/index.m3u8").await.status()
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap(), StatusCode::OK);
        }
        assert_eq!(factory.started.load(Ordering::SeqCst), 1);
        manager.shutdown(Duration::from_secs(2));
        assert_eq!(manager.live_sessions(), 0);
        assert_eq!(
            get(&route, "/clock/index.m3u8").await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(sessions_on_disk(dir.path()), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn last_router_drop_cancels_even_if_observer_panics() {
        let dir = tempfile::tempdir().unwrap();
        let transitions = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&transitions);
        let manager = SessionManager::new(
            dir.path(),
            Fake::new(Behaviour::Healthy),
            Gate::with(&["clock"], limits()),
            Box::new(move |snapshot| {
                lock(&seen).push(snapshot.state);
                // Exercise the actual catch_unwind boundary without the process
                // panic hook. Synchronous symbolication can otherwise consume the
                // worker stall budget before spawn_worker even runs (#541).
                std::panic::resume_unwind(Box::new("observer failed"));
            }),
            fast(),
        )
        .unwrap();
        let private = manager.inner.root.path().to_owned();
        let route = router(manager);
        assert_eq!(
            get(&route, "/clock/index.m3u8").await.status(),
            StatusCode::OK
        );
        drop(route);
        wait_until("private tree retired", || !private.exists()).await;
        let states = lock(&transitions);
        assert_eq!(states.first(), Some(&SessionState::Starting));
        assert!(states.contains(&SessionState::Running), "{states:?}");
        assert!(states.contains(&SessionState::Idle), "{states:?}");
        assert!(!states.contains(&SessionState::Failed), "{states:?}");
    }
}
