//! ISO recording: one source on its own, as received
//! (`docs/architecture/iso-recorder.md`, #95).
//!
//! The thread that reads a source's connection offers every packet to its
//! [`Tap`]. Without a recording that is one atomic load. With one it takes a
//! shared reference of the packet and tries to queue it; it never waits and never
//! copies the packet's bytes. A [`Recorder`] owns the other end on a thread of its
//! own, which alone touches the disk (invariants #1 and #10).

use multiview_clocksys::SpawnAs as _;
use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ffmpeg_next as ffmpeg;
use multiview_config::recording::{IsoContainer, IsoRecording, RemuxFormat};
use multiview_core::time::Rational;
use multiview_engine::recording_disk::{DiskAdmission, DiskDecision, RecordingKind};
use multiview_ffmpeg::mux::Muxer;
use multiview_ffmpeg::packet::{EncodedPacket, StreamCodecParameters};
use multiview_framestore::SwapCell;
use sha2::Digest as _;

#[path = "iso_hevc.rs"]
mod hevc;

/// Packets one recording may queue.
const QUEUE_PACKETS: usize = 4096;
/// Bytes one recording may queue: about 25 s at 20 Mbit/s.
const QUEUE_BYTES: usize = 64 * 1024 * 1024;
/// Bytes all recordings together may queue.
const TOTAL_BYTES: usize = 512 * 1024 * 1024;
/// A picture timestamp further ahead than this is a splice, as for the audio rail.
const SPLICE_NS: i64 = 10_000_000_000;
/// A writer with work and no progress for this long counts as stuck.
const STUCK: Duration = Duration::from_secs(10);
/// How long [`Recorder::stop`] waits for the last file.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// How long the writer waits before it looks at a full disk again.
const DISK_RETRY: Duration = Duration::from_secs(5);

static TOTAL_QUEUED: AtomicUsize = AtomicUsize::new(0);

/// One stream of a connection.
#[derive(Clone)]
struct Stream {
    index: usize,
    kind: &'static str,
    codec: String,
    /// `None` for a stream that is not recorded.
    parameters: Option<StreamCodecParameters>,
    time_base: Rational,
}

enum Item {
    /// A connection begins, or packets were lost: a file must not go across it. The
    /// writer gets a copy of its own; this happens once per file at most.
    Begin(Vec<Stream>),
    Packet {
        stream: usize,
        packet: EncodedPacket,
        credit: Credit,
    },
}

/// Queued bytes, given back when the item is gone.
struct Credit {
    own: Arc<AtomicUsize>,
    bytes: usize,
}

impl Credit {
    fn take(own: &Arc<AtomicUsize>, bytes: usize) -> Option<Self> {
        // Taken first and given back by the drop, so that no two can share the last room.
        let mine = own.fetch_add(bytes, Ordering::AcqRel);
        let all = TOTAL_QUEUED.fetch_add(bytes, Ordering::AcqRel);
        let credit = Self {
            own: Arc::clone(own),
            bytes,
        };
        let fits =
            mine.saturating_add(bytes) <= QUEUE_BYTES && all.saturating_add(bytes) <= TOTAL_BYTES;
        fits.then_some(credit)
    }
}

impl Drop for Credit {
    fn drop(&mut self) {
        self.own.fetch_sub(self.bytes, Ordering::AcqRel);
        TOTAL_QUEUED.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// The end of a recording's queue that the read thread uses.
struct Feed {
    generation: u64,
    sender: SyncSender<Item>,
    queued: Arc<AtomicUsize>,
    shared: Arc<Shared>,
}

/// Where a source's connections meet its recording.
#[derive(Default)]
pub struct Tap {
    armed: AtomicBool,
    feed: SwapCell<Option<Arc<Feed>>>,
}

impl std::fmt::Debug for Tap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tap")
            .field("armed", &self.armed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// The tap of source `id`. Control and connection set-up only, never per packet.
#[must_use]
pub fn tap(id: &str) -> Arc<Tap> {
    static TAPS: OnceLock<Mutex<HashMap<String, Arc<Tap>>>> = OnceLock::new();
    let mut taps = TAPS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Arc::clone(taps.entry(id.to_owned()).or_default())
}

/// One connection of a source, on its read thread.
pub(crate) struct Connection {
    tap: Arc<Tap>,
    streams: Vec<Stream>,
    /// The stream whose key frames begin a file.
    lead: Option<usize>,
    /// The recording that knows this connection.
    known: Option<u64>,
    /// Packets were lost: nothing is queued before the next key frame.
    lost: bool,
}

impl Connection {
    /// A connection that opened as `input`, with its picture on `video`.
    pub(crate) fn new(
        tap: Arc<Tap>,
        input: &ffmpeg::format::context::Input,
        video: Option<usize>,
    ) -> Self {
        let streams = input
            .streams()
            .map(|stream| {
                let parameters = stream.parameters();
                let (kind, recorded) = match parameters.medium() {
                    ffmpeg::media::Type::Video => ("video", Some(stream.index()) == video),
                    ffmpeg::media::Type::Audio => ("audio", true),
                    ffmpeg::media::Type::Subtitle => ("subtitle", false),
                    _ => ("data", false),
                };
                Stream {
                    index: stream.index(),
                    kind,
                    codec: parameters.id().name().to_owned(),
                    parameters: recorded.then(|| StreamCodecParameters::for_remux(&parameters)),
                    time_base: multiview_ffmpeg::from_ff_rational(stream.time_base()),
                }
            })
            .collect();
        Self {
            tap,
            streams,
            lead: video,
            known: None,
            lost: false,
        }
    }

    /// Offer one packet. Never waits.
    pub(crate) fn offer(&mut self, packet: &ffmpeg::codec::packet::Packet) {
        if !self.tap.armed.load(Ordering::Acquire) {
            return;
        }
        let Some(feed) = self.tap.feed.load() else {
            return;
        };
        let stream = packet.stream();
        if !self
            .streams
            .iter()
            .any(|s| s.index == stream && s.parameters.is_some())
        {
            return;
        }
        let begins = self.lead.is_none_or(|lead| lead == stream) && packet.is_key();
        if self.known != Some(feed.generation) || self.lost {
            if !begins {
                if self.lost {
                    feed.shared.lost.fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
            let begin = Item::Begin(self.streams.clone());
            if feed.sender.try_send(begin).is_err() {
                feed.shared.lost.fetch_add(1, Ordering::Relaxed);
                self.lost = true;
                self.known = Some(feed.generation);
                return;
            }
            self.known = Some(feed.generation);
            self.lost = false;
        }
        let queued = Credit::take(&feed.queued, packet.size()).and_then(|credit| {
            let packet = EncodedPacket::shared_from(packet).ok()?;
            let item = Item::Packet {
                stream,
                packet,
                credit,
            };
            match feed.sender.try_send(item) {
                Ok(()) => Some(()),
                Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => None,
            }
        });
        if queued.is_none() {
            feed.shared.lost.fetch_add(1, Ordering::Relaxed);
            self.lost = true;
        }
    }
}

/// What a recording is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Waiting for the source's next key frame.
    Waiting,
    /// Writing a file.
    Recording,
    /// The disk is too full to begin a file.
    DiskFull,
    /// The last write failed; it tries again at the next key frame.
    Failing,
    /// A write has not returned for [`STUCK`].
    Stuck,
    /// Ended.
    Stopped,
}

/// A recording's status.
#[derive(Debug, Clone)]
pub struct Status {
    /// What it is doing.
    pub state: State,
    /// Finished files.
    pub files: u64,
    /// Bytes in finished files.
    pub bytes: u64,
    /// Packets that were not recorded because the queue was full.
    pub lost_packets: u64,
    /// Sound tracks of the source's connection, once there was one.
    pub audio_tracks: Option<u32>,
    /// The last error, without a path.
    pub last_error: Option<String>,
}

struct Shared {
    encoder: Mutex<std::sync::Weak<Mutex<std::process::Child>>>,
    state: Mutex<(State, Option<String>)>,
    files: AtomicU64,
    bytes: AtomicU64,
    lost: AtomicU64,
    /// Sound tracks of the connection, plus one; 0 before there was one.
    sound: AtomicU32,
    /// Since when the writer has been busy with one item, in ms of `started`; 0: idle.
    busy_since: AtomicU64,
    started: Instant,
    stop: AtomicBool,
    /// The writer is gone and the source can be recorded again.
    ended: AtomicBool,
    /// [`Recorder::stop`] gave up: files are left as they are.
    abandoned: AtomicBool,
}

impl Shared {
    fn abort_encoder(&self) {
        if let Some(child) = self
            .encoder
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
        {
            let mut child = child.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = child.kill();
            let _ = child.try_wait();
        }
    }

    fn set(&self, state: State, error: Option<String>) {
        let mut now = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        now.0 = state;
        if error.is_some() {
            now.1 = error;
        }
    }

    fn millis(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    }
}

/// A running recording of one source.
pub struct Recorder {
    source: String,
    tap: Arc<Tap>,
    shared: Arc<Shared>,
    done: Mutex<Receiver<()>>,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl Recorder {
    /// Record source `id` as `settings` say, below `root`.
    ///
    /// # Errors
    /// Why it cannot: another recording of the source runs, the settings have no
    /// folder, or the folder cannot be used.
    pub fn start(id: &str, root: &Path, settings: &IsoRecording) -> Result<Self, String> {
        Self::start_inner(id, root, settings, None)
    }

    pub(crate) fn start_hevc(
        source: &multiview_config::Source,
        root: &Path,
        settings: &IsoRecording,
    ) -> Result<Self, String> {
        let multiview_config::SourceKind::Hls { url, .. } = &source.kind else {
            return Err("HEVC recording requires HLS".into());
        };
        // The encoder sees this URL in argv. Never pass userinfo or signed queries.
        if !url.starts_with("https://")
            || url.contains(['@', '?', '#', '\\'])
            || url.chars().any(char::is_whitespace)
        {
            return Err("HEVC needs a public HTTPS playlist without credentials".into());
        }
        if settings.retention.keep_duration_seconds.is_none()
            || settings.retention.keep_size_gib.is_some()
            || settings.retention.max_segments.is_some()
        {
            return Err("HEVC requires duration-only retention".into());
        }
        if !settings.container.is_default() {
            return Err("HEVC recording requires HLS and Matroska".into());
        }
        Self::start_inner(&source.id, root, settings, Some(source.clone()))
    }

    // Both paths reserve and release the same exclusive source slot.
    #[allow(clippy::too_many_lines)]
    fn start_inner(
        id: &str,
        root: &Path,
        settings: &IsoRecording,
        transcode: Option<multiview_config::Source>,
    ) -> Result<Self, String> {
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let folder = prepare_folder(root, settings.location.as_deref().map(Path::new), id)?;
        let disk = DiskAdmission::new(settings.disk, RecordingKind::Iso)
            .ok_or("the disk limits cannot be used")?;
        let format = match settings.container {
            IsoContainer::Remux {
                format: RemuxFormat::Mkv,
            } => Format::Matroska,
            IsoContainer::Remux {
                format: RemuxFormat::Ts,
            } => Format::MpegTs,
            _ => return Err("this container is not supported yet".to_owned()),
        };
        let tap = tap(id);
        if tap.armed.swap(true, Ordering::AcqRel) {
            return Err("the source is being recorded already".to_owned());
        }
        let shared = Arc::new(Shared {
            encoder: Mutex::default(),
            state: Mutex::new((State::Waiting, None)),
            files: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            sound: AtomicU32::new(0),
            busy_since: AtomicU64::new(0),
            started: Instant::now(),
            stop: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
        });
        let (sender, items) = std::sync::mpsc::sync_channel(QUEUE_PACKETS);
        let (finished, done) = std::sync::mpsc::sync_channel(1);
        if let Some(source) = transcode {
            let progress = Arc::clone(&shared);
            let slot = Arc::clone(&tap);
            std::thread::Builder::new()
                .name("multiview-iso-hevc".to_owned())
                .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
                    hevc::run(&source, &folder, &progress);
                    slot.armed.store(false, Ordering::Release);
                    progress.ended.store(true, Ordering::Release);
                    let _ = finished.try_send(());
                })
                .map_err(|error| {
                    tap.armed.store(false, Ordering::Release);
                    format!("HEVC worker could not start: {error}")
                })?;
            return Ok(Self {
                source: id.to_owned(),
                tap,
                shared,
                done: Mutex::new(done),
            });
        }
        let (checksums, finished_files) = std::sync::mpsc::channel::<(String, serde_json::Value)>();
        let checked = folder.clone();
        std::thread::Builder::new()
            .name("multiview-iso-checksum".to_owned())
            .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
                for (name, mut notes) in finished_files {
                    let result = sha256(&checked.join(&name)).and_then(|sum| {
                        if let Some(entry) = notes.get_mut("sha256") {
                            *entry = serde_json::Value::String(sum);
                        }
                        write_notes(&checked, &name, &notes)
                    });
                    if let Err(error) = result {
                        tracing::warn!(file = %name, %error, "iso recording: no checksum was added");
                    }
                }
            })
            .map_err(|e| {
                tap.armed.store(false, Ordering::Release);
                format!("the checksums could not start: {e}")
            })?;
        let mut writer = Writer {
            source: id.to_owned(),
            folder,
            format,
            length_ns: i64::try_from(settings.segment.duration().as_nanos()).unwrap_or(i64::MAX),
            disk,
            shared: Arc::clone(&shared),
            streams: Vec::new(),
            open: None,
            number: 0,
            last_dts_ns: None,
            retry_at: None,
            checksums,
        };
        let writer_tap = Arc::clone(&tap);
        let spawned = std::thread::Builder::new()
            .name("multiview-iso-writer".to_owned())
            .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
                writer.run(&items);
                // The slot is free only now: a stuck write keeps it taken.
                writer_tap.feed.store(None);
                writer_tap.armed.store(false, Ordering::Release);
                writer.shared.ended.store(true, Ordering::Release);
                let _ = finished.try_send(());
            });
        if let Err(error) = spawned {
            tap.armed.store(false, Ordering::Release);
            return Err(format!("the writer could not start: {error}"));
        }
        tap.feed.store(Some(Arc::new(Feed {
            generation: GENERATION.fetch_add(1, Ordering::Relaxed),
            sender,
            queued: Arc::default(),
            shared: Arc::clone(&shared),
        })));
        Ok(Self {
            source: id.to_owned(),
            tap,
            shared,
            done: Mutex::new(done),
        })
    }

    /// What it is doing now.
    #[must_use]
    pub fn status(&self) -> Status {
        let (mut state, last_error) = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let since = self.shared.busy_since.load(Ordering::Acquire);
        let busy = Duration::from_millis(self.shared.millis().saturating_sub(since));
        // Given up by a stop, and still not back.
        let given_up = self.shared.abandoned.load(Ordering::Acquire) && !self.ended();
        if given_up || (since != 0 && busy >= STUCK) {
            state = State::Stuck;
        }
        Status {
            state,
            files: self.shared.files.load(Ordering::Acquire),
            bytes: self.shared.bytes.load(Ordering::Acquire),
            lost_packets: self.shared.lost.load(Ordering::Acquire),
            audio_tracks: self.shared.sound.load(Ordering::Acquire).checked_sub(1),
            last_error,
        }
    }

    /// End the recording. Waits a short time for the last file; `false` when the
    /// writer did not finish it, which leaves it incomplete. The source cannot be
    /// recorded again before [`Self::ended`].
    #[must_use]
    pub fn stop(&self) -> bool {
        self.finish_by(Instant::now() + STOP_GRACE)
    }

    /// [`Self::stop`] for many at once, all within one grace. Returns the sources
    /// whose last file is incomplete.
    #[must_use]
    pub fn stop_all(recorders: &[Arc<Self>]) -> Vec<String> {
        for recorder in recorders {
            recorder.end();
        }
        let deadline = Instant::now() + STOP_GRACE;
        recorders
            .iter()
            .filter(|recorder| !recorder.finish_by(deadline))
            .map(|recorder| recorder.source.clone())
            .collect()
    }

    /// Whether the writer is gone. It can outlive [`Self::stop`] on a stuck disk.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    fn finish_by(&self, deadline: Instant) -> bool {
        self.end();
        let done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        let left = deadline.saturating_duration_since(Instant::now());
        let finished = !matches!(done.recv_timeout(left), Err(RecvTimeoutError::Timeout));
        if !finished {
            self.shared.abandoned.store(true, Ordering::Release);
            self.shared.abort_encoder();
        }
        finished
    }
}

impl Recorder {
    /// Take no more packets and let the writer finish.
    fn end(&self) {
        if !self.shared.stop.swap(true, Ordering::AcqRel) {
            self.tap.feed.store(None);
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.end();
        self.shared.abort_encoder();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Matroska,
    MpegTs,
}

impl Format {
    const fn muxer(self) -> &'static str {
        match self {
            Self::Matroska => "matroska",
            Self::MpegTs => "mpegts",
        }
    }

    const fn extension(self) -> &'static str {
        match self {
            Self::Matroska => "mkv",
            Self::MpegTs => "ts",
        }
    }
}

/// The file being written.
struct Open {
    muxer: Muxer,
    partial: PathBuf,
    name: String,
    /// Source stream index to the stream in the file.
    map: HashMap<usize, usize>,
    began_unix_ms: u64,
    first_dts_ns: Option<i64>,
    /// The original timestamp of the first packet of each source stream.
    first_ts: HashMap<usize, i64>,
    packets: u64,
    skipped: u64,
    /// The write that ended the file early.
    failed: Option<String>,
}

struct Writer {
    source: String,
    folder: PathBuf,
    format: Format,
    length_ns: i64,
    disk: DiskAdmission,
    shared: Arc<Shared>,
    streams: Vec<Stream>,
    open: Option<Open>,
    number: u64,
    last_dts_ns: Option<i64>,
    /// Do not look at the disk again before this.
    retry_at: Option<Instant>,
    /// Finished files that still need a checksum.
    checksums: std::sync::mpsc::Sender<(String, serde_json::Value)>,
}

/// Write `notes` beside the recording `name`, whole or not at all.
fn write_notes(folder: &Path, name: &str, notes: &serde_json::Value) -> std::io::Result<()> {
    let text = serde_json::to_vec_pretty(notes)?;
    let partial = folder.join(format!("{name}.json.partial"));
    match std::fs::remove_file(&partial) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)?;
    std::io::Write::write_all(&mut file, &text)?;
    file.sync_all()?;
    std::fs::rename(partial, folder.join(format!("{name}.json")))
}

fn sha256(path: &Path) -> std::io::Result<String> {
    use std::fmt::Write as _;
    let mut file = std::fs::File::open(path)?;
    let mut hash = sha2::Sha256::new();
    let mut buffer = vec![0_u8; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(buffer.get(..read).unwrap_or_default());
    }
    Ok(hash.finalize().iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    }))
}

impl Writer {
    fn run(&mut self, items: &Receiver<Item>) {
        // What is queued at a stop still belongs to the recording, until it is given up.
        while !self.shared.abandoned.load(Ordering::Acquire) {
            let item = match items.recv_timeout(Duration::from_millis(100)) {
                Ok(item) => item,
                Err(RecvTimeoutError::Timeout) if !self.shared.stop.load(Ordering::Acquire) => {
                    continue
                }
                Err(_) => break,
            };
            let now = self.shared.millis();
            self.shared.busy_since.store(now, Ordering::Release);
            self.handle(item);
            self.shared.busy_since.store(0, Ordering::Release);
        }
        let now = self.shared.millis();
        self.shared.busy_since.store(now, Ordering::Release);
        self.close();
        self.shared.busy_since.store(0, Ordering::Release);
        self.shared.set(State::Stopped, None);
    }

    fn handle(&mut self, item: Item) {
        match item {
            Item::Begin(streams) => {
                self.close();
                let sound = streams
                    .iter()
                    .filter(|s| s.kind == "audio" && s.parameters.is_some())
                    .count();
                let sound = u32::try_from(sound).unwrap_or(u32::MAX - 1);
                self.shared.sound.store(sound + 1, Ordering::Release);
                self.streams = streams;
                self.last_dts_ns = None;
            }
            Item::Packet {
                stream,
                packet,
                credit,
            } => {
                self.packet(stream, packet);
                drop(credit);
            }
        }
    }

    fn packet(&mut self, stream: usize, packet: EncodedPacket) {
        let Some(info) = self.streams.iter().find(|s| s.index == stream) else {
            return;
        };
        let has_picture = self
            .streams
            .iter()
            .any(|s| s.kind == "video" && s.parameters.is_some());
        let leads = !has_picture || info.kind == "video";
        let at = packet
            .dts()
            .or_else(|| packet.pts())
            .and_then(|ts| to_ns(ts, info.time_base));
        if leads {
            if let Some(at) = at {
                let spliced = self
                    .last_dts_ns
                    .is_some_and(|last| at < last || at.saturating_sub(last) > SPLICE_NS);
                let full = self
                    .open
                    .as_ref()
                    .and_then(|open| open.first_dts_ns)
                    .is_some_and(|first| at.saturating_sub(first) >= self.length_ns);
                self.last_dts_ns = Some(at);
                if spliced || (full && packet.is_keyframe()) {
                    self.close();
                }
            }
        }
        if self.open.is_none() {
            if !(leads && packet.is_keyframe()) {
                return;
            }
            self.begin();
        }
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let Some(&target) = open.map.get(&stream) else {
            return;
        };
        let ts = packet.pts().or_else(|| packet.dts());
        let Some(ts) = ts else {
            // No container can place a packet without a time.
            open.skipped = open.skipped.saturating_add(1);
            return;
        };
        if leads && open.first_dts_ns.is_none() {
            open.first_dts_ns = at;
        }
        open.first_ts.entry(stream).or_insert(ts);
        match open.muxer.write_packet(target, packet.into_owned_packet()) {
            Ok(()) => open.packets = open.packets.saturating_add(1),
            Err(error) => {
                // Also a clock of the sound that goes back ends here. What is written
                // stays usable: the file gets its end like any other.
                tracing::warn!(source = %self.source, %error, "iso recording: a write failed; the file ends here");
                let error = format!("write failed: {error}");
                open.failed = Some(error.clone());
                self.close();
                self.shared.set(State::Failing, Some(error));
            }
        }
    }

    /// Begin a file, if the disk has room.
    fn begin(&mut self) {
        if self.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        self.retry_at = None;
        let space = multiview_telemetry::recording_disk::probe(&self.folder);
        // A lost sensor latches; every new file is a fresh try with a fresh probe.
        let decision = match self.disk.check(space) {
            DiskDecision::Disarm => self.disk.rearm(space),
            other => other,
        };
        if decision != DiskDecision::Allow {
            self.retry_at = Some(Instant::now() + DISK_RETRY);
            self.shared.set(
                State::DiskFull,
                Some("the disk is too full or cannot be read".to_owned()),
            );
            return;
        }
        match self.create() {
            Ok(open) => {
                self.open = Some(open);
                self.shared.set(State::Recording, None);
            }
            Err(error) => {
                self.retry_at = Some(Instant::now() + DISK_RETRY);
                tracing::warn!(source = %self.source, %error, "iso recording: a file could not be opened");
                self.shared.set(State::Failing, Some(error));
            }
        }
    }

    fn create(&mut self) -> Result<Open, String> {
        let began_unix_ms = unix_ms();
        let (name, partial) = loop {
            self.number = self.number.saturating_add(1);
            let name = format!(
                "{}_{}_{:04}.{}",
                safe_name(&self.source),
                utc_stamp(began_unix_ms / 1_000),
                self.number,
                self.format.extension()
            );
            let partial = self.folder.join(format!("{name}.partial"));
            // Never write over anything, not even a link that leads nowhere.
            let free = |path: &Path| std::fs::symlink_metadata(path).is_err();
            if free(&partial) && free(&self.folder.join(&name)) {
                break (name, partial);
            }
        };
        let mut muxer = Muxer::create_with_options(
            &partial,
            self.format.muxer(),
            &[
                // One shift for all streams, so that the file starts at zero.
                ("avoid_negative_ts", "make_zero"),
                ("max_interleave_delta", "1000000"),
            ],
        )
        .map_err(|e| format!("open failed: {e}"))?;
        let mut map = HashMap::new();
        for stream in &self.streams {
            if let Some(parameters) = &stream.parameters {
                let index = muxer
                    .add_stream_from_parameters(parameters, stream.time_base)
                    .map_err(|e| format!("a {} stream was refused: {e}", stream.codec))?;
                map.insert(stream.index, index);
            }
        }
        muxer
            .write_header()
            .map_err(|e| format!("the header was refused: {e}"))?;
        Ok(Open {
            muxer,
            partial,
            name,
            map,
            began_unix_ms,
            first_dts_ns: None,
            first_ts: HashMap::new(),
            packets: 0,
            skipped: 0,
            failed: None,
        })
    }

    /// Finish the open file: trailer, flush, checksum, manifest, then its name.
    fn close(&mut self) {
        let Some(mut open) = self.open.take() else {
            return;
        };
        let failed = open.failed.take();
        let result = open
            .muxer
            .finish()
            .map_err(|e| format!("the end was not written: {e}"))
            .and_then(|()| {
                let Open {
                    muxer,
                    partial,
                    name,
                    began_unix_ms,
                    first_ts,
                    packets,
                    skipped,
                    ..
                } = open;
                drop(muxer);
                self.publish(&partial, &name, |bytes| {
                    let mut notes =
                        self.manifest(&name, bytes, began_unix_ms, &first_ts, packets, skipped);
                    if let (Some(notes), Some(error)) = (notes.as_object_mut(), failed) {
                        notes.insert("ended_by_error".to_owned(), error.into());
                    }
                    notes
                })
            });
        match result {
            Ok(bytes) => {
                self.shared.files.fetch_add(1, Ordering::AcqRel);
                self.shared.bytes.fetch_add(bytes, Ordering::AcqRel);
                self.shared.set(State::Waiting, None);
            }
            Err(error) => {
                tracing::warn!(source = %self.source, %error, "iso recording: a file was left incomplete");
                // Not one more incomplete file at every key frame.
                self.retry_at = Some(Instant::now() + DISK_RETRY);
                self.shared.set(State::Failing, Some(error));
            }
        }
    }

    /// Flush the file, write its notes and give it its name. The checksum needs the
    /// whole file again, which can take longer than the queue lasts, so it is added to
    /// the notes on a thread of its own.
    fn publish(
        &self,
        partial: &Path,
        name: &str,
        manifest: impl FnOnce(u64) -> serde_json::Value,
    ) -> Result<u64, String> {
        let io = |e: std::io::Error| format!("the file was not finished: {}", e.kind());
        let file = std::fs::File::open(partial).map_err(io)?;
        file.sync_all().map_err(io)?;
        let bytes = file.metadata().map_err(io)?.len();
        let given_up = || {
            let given_up = self.shared.abandoned.load(Ordering::Acquire);
            given_up.then(|| "the recording was given up before the file was finished".to_owned())
        };
        given_up().map_or(Ok(()), Err)?;
        let notes = manifest(bytes);
        write_notes(&self.folder, name, &notes).map_err(io)?;
        // The notes have been to the disk, which can take as long as it likes.
        given_up().map_or(Ok(()), Err)?;
        std::fs::rename(partial, self.folder.join(name)).map_err(io)?;
        std::fs::File::open(&self.folder)
            .and_then(|folder| folder.sync_all())
            .map_err(io)?;
        if self.checksums.send((name.to_owned(), notes)).is_err() {
            tracing::warn!(source = %self.source, "iso recording: no checksum was added");
        }
        Ok(bytes)
    }

    #[allow(clippy::too_many_arguments)] // reason: the parts of one document.
    fn manifest(
        &self,
        name: &str,
        bytes: u64,
        began_unix_ms: u64,
        first_ts: &HashMap<usize, i64>,
        packets: u64,
        skipped: u64,
    ) -> serde_json::Value {
        let streams: Vec<_> = self
            .streams
            .iter()
            .map(|stream| {
                serde_json::json!({
                    "index": stream.index,
                    "kind": stream.kind,
                    "codec": stream.codec,
                    "recorded": stream.parameters.is_some(),
                    "time_base": [stream.time_base.num, stream.time_base.den],
                    "first_timestamp": first_ts.get(&stream.index),
                })
            })
            .collect();
        serde_json::json!({
            "version": 1,
            "source": self.source,
            "file": name,
            "bytes": bytes,
            "sha256": null,
            "began_unix_ms": began_unix_ms,
            "ended_unix_ms": unix_ms(),
            "origin": "as_received",
            "streams": streams,
            "packets": packets,
            "packets_without_time": skipped,
            "packets_lost_so_far": self.shared.lost.load(Ordering::Acquire),
        })
    }
}

/// The folder of source `id`: in `chosen`, which has to be inside `root`, or in `root`
/// itself. Missing folders below `root` are made. None of them may be a link.
fn prune_hevc(folder: &Path, seconds: u64) {
    // Only the single writer for this source calls this. Keep the newest segment
    // even if the source stalled, and never follow links or remove locked takes.
    let Some(prefix) = folder.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let mut takes = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((attempt, suffix)) = name
            .to_str()
            .and_then(|n| n.strip_prefix(prefix))
            .and_then(|n| n.strip_prefix('_'))
            .and_then(|n| n.strip_suffix(".mkv"))
            .and_then(|n| n.split_once('_'))
        else {
            continue;
        };
        let Some((stamp, sequence)) = suffix.split_once('_') else {
            continue;
        };
        if sequence.len() != 6 || !sequence.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if stamp.len() != 16
            || !stamp.bytes().enumerate().all(|(i, b)| match i {
                8 => b == b'T',
                15 => b == b'Z',
                _ => b.is_ascii_digit(),
            })
            || attempt.len() < 13
            || !attempt.bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_file() && !meta.permissions().readonly() {
            if let Ok(modified) = meta.modified() {
                takes.push((modified, entry.path()));
            }
        }
    }
    takes.sort_unstable();
    takes.pop();
    for (modified, path) in takes {
        if modified.elapsed().is_ok_and(|age| age.as_secs() > seconds)
            && path
                .with_extension("lock")
                .try_exists()
                .is_ok_and(|exists| !exists)
            && path
                .with_extension("mkv.lock")
                .try_exists()
                .is_ok_and(|exists| !exists)
        {
            if let Err(error) = std::fs::remove_file(&path) {
                tracing::warn!(%error, "cannot expire HEVC segment");
            }
        }
    }
}

fn prepare_folder(root: &Path, chosen: Option<&Path>, id: &str) -> Result<PathBuf, String> {
    let is_folder =
        |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir());
    if !root.is_absolute() || !is_folder(root) {
        return Err("the recording folder of this server is not there".to_owned());
    }
    let inside = chosen
        .map_or(Ok(Path::new("")), |chosen| chosen.strip_prefix(root))
        .map_err(|_| "the folder has to be inside the recording folder of this server")?;
    let plain = |part: &std::path::Component<'_>| matches!(part, std::path::Component::Normal(_));
    if !inside.components().all(|part| plain(&part)) {
        return Err("the folder has to be inside the recording folder of this server".to_owned());
    }
    let mut folder = root.to_path_buf();
    let name = safe_name(id);
    // Each is checked before anything is made inside it.
    for part in inside.iter().chain([std::ffi::OsStr::new(&name)]) {
        folder.push(part);
        match std::fs::create_dir(&folder) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(format!("the folder cannot be made: {}", e.kind()));
            }
            _ => {}
        }
        if !is_folder(&folder) {
            return Err("the folder must be a folder and not a link".to_owned());
        }
    }
    Ok(folder)
}

/// `id` as part of a file name: letters, digits, `-` and `_`, with a short checksum
/// when anything had to be changed, so that two sources never share a name.
fn safe_name(id: &str) -> String {
    let mut name: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if name != id {
        use std::fmt::Write as _;
        name.push('-');
        for byte in sha2::Sha256::digest(id.as_bytes()).iter().take(4) {
            let _ = write!(name, "{byte:02x}");
        }
    }
    name
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// `20261226T041500Z` for seconds since 1970.
fn utc_stamp(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Days to a date, counted in 400-year eras that begin on 1 March.
    let z = days + 719_468;
    let (era, day) = (z / 146_097, z % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let of_year = day - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let date = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}{month:02}{date:02}T{:02}{:02}{:02}Z",
        rest / 3_600,
        rest / 60 % 60,
        rest % 60
    )
}

fn to_ns(ts: i64, base: Rational) -> Option<i64> {
    if base.den == 0 {
        return None;
    }
    let ns = i128::from(ts) * i128::from(base.num) * 1_000_000_000 / i128::from(base.den);
    i64::try_from(ns).ok()
}

#[cfg(test)]
#[path = "iso_recorder_tests.rs"]
mod tests;
