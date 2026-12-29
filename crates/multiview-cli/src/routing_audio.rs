//! Routed outputs' audio (ADR-0108 slices 1-2, design §5.1-§5.3, §5.5).
//!
//! Every output has an audio **choice** ([`AudioChoice`]): `Follow` (the
//! default: the audio of its video feed), `Program`, `Silence`, one source's
//! audio, or one discrete audio-routing track. The choice resolved against
//! the output's video bus is the audio the output carries. Program keeps the
//! shared program AAC stream (today, unchanged). A change of an output's
//! audio opens a **private encoded audio bus** for that output: one CPU AAC
//! encoder on the **global AAC grid** (first frame at the first multiple of
//! 1024 at or after `total_at(T_admit)`), fed the output's *current* audio
//! until the grid boundary `G` of the move, then an equal-power crossfade of
//! one tick of samples to the new audio, then the new audio only. At `G` the
//! output's program-audio slot moves from the shared stage to the private
//! stage ([`RenditionDispatcher::rebind_audio`]); both encoders coded the same
//! signal up to `G` (Rule 2), so the boundary joins two encodings of one
//! signal.
//!
//! **Return to the shared stream** (§5.2). Once a private bus carries the
//! program mix again, no fade is pending or running, and it has been fed at
//! least [`RETURN_AFTER_SAMPLES`] (4 AAC frames) since its last fade ended,
//! the output's slot moves back to the shared program stage at the next grid
//! boundary `G'` and the bus closes when the dispatcher reports that move.
//! Both encoders coded the identical post-loudnorm program PCM for at least
//! four frames before `G'`.
//!
//! **Steady AAC fan-out (#783).** Two settled, sample-aligned outputs can
//! share the worker and dispatcher stage, never a fade or a binding cursor.
//! An output changes stages only on a global AAC boundary after both encoders
//! have processed the same signal for at least four frames. A new take either
//! reclaims an exclusive worker or primes a private worker while the shared
//! stage keeps serving its subscribers. Only the final detach retires it.
//!
//! **One fade at a time.** A change requested while a fade runs is queued: it
//! starts from the running fade's target at the first grid boundary at or
//! after the end of the tick block in which that fade ends (never two
//! overlapping fades, never a step). A change not
//! yet started is replaced (latest wins). Per output this is O(1) state.
//!
//! Isolation (invariants #1/#10): nothing here runs on the output clock. The
//! bake consumer only mixes one tick of PCM per live bus and `try_send`s
//! it to that bus's own encode thread (bounded; full = the bus fails alone,
//! counted). Encoded packets come back on a bounded channel (`try_send`;
//! full = the bus fails alone). The dispatcher's dynamic audio stage never
//! gates a base window. The consumer never joins or waits for a bus thread.

use multiview_clocksys::SpawnAs as _;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::time::Instant;

use multiview_audio::cadence::SampleClock;
use multiview_audio::crossfade::{grid_ceil, take_fade_len, TakeCrossfade, AAC_FRAME_SAMPLES};
use multiview_audio::format::AudioBlock;
use multiview_core::time::Rational;
use multiview_ffmpeg::EncodedPacket;
use multiview_framestore::SwapCell;
use multiview_output::{AudioEncodeConfig, AudioRenditionEncoder};

use crate::binding_delivery::WindowDelivery;
use crate::rendition_dispatch::{DispatchError, MoveOutcome, RenditionDispatcher};
use crate::rendition_workers::DtsWatermark;
use crate::routing_aux::PictureBus;

/// One private bus's PCM queue depth, in ticks (a job is a few KB).
pub(crate) const PRIVATE_AUDIO_QUEUE: usize = 8;
/// Encoded private-audio events queued toward the consumer (all buses).
const AUDIO_EVENT_QUEUE: usize = 64;
/// Minimum encoded audio before `G` on a private bus (Rule 2: the encoder
/// has coded the old signal for at least two frames before the boundary).
const WARM_FRAMES: u64 = 2;
/// Samples a private bus carrying the program mix must have been fed since
/// its last fade before the output returns to the shared program stream
/// (4 AAC frames, 85 ms at 48 kHz; design §5.2).
pub(crate) const RETURN_AFTER_SAMPLES: u64 = 4 * AAC_FRAME_SAMPLES;
/// At most one background re-prime attempt per output per interval.
const RETRY_TICKS: u64 = 30;
const MAX_RETRY_TICKS: u64 = 960;
/// Includes retiring threads that have not returned from the encoder yet.
const MAX_AUDIO_THREADS: usize = 10;

/// Per-source linear route gain (`gain_db`, `mute`) of `audio-routing`
/// (§5.5), read live on the consumer.
pub(crate) type RouteGain = Arc<dyn Fn(&str) -> f32 + Send + Sync>;

/// The live `media_player` alias map (ADR-M012): a feed `audio = source:<id>`
/// naming an alias reads its player's strip. One wait-free load per tick.
pub(crate) type ChannelAliases = Arc<dyn Fn() -> Arc<HashMap<String, String>> + Send + Sync>;

/// Test seam: called by a private bus's encode thread before each job with
/// the job's index (block or panic to inject a stalled or crashing worker).
#[cfg(test)]
pub(crate) type WorkerHook = Arc<dyn Fn(u64) + Send + Sync>;

/// An output's explicit audio choice (ADR-0108 §5.1, §6.1).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AudioChoice {
    /// The audio of the output's video feed (the default).
    #[default]
    Follow,
    /// The program mix.
    Program,
    /// Silence.
    Silence,
    /// One source's own audio, with its `audio-routing` gain and mute.
    Source(String),
    /// One discrete `audio-routing` track: `input` is that route's
    /// `input_id` (resolved by the control plane at take time); its clean
    /// block is carried without the route gain, as discrete tracks are.
    Track {
        /// The track name (`target_track`).
        name: String,
        /// The route's input id.
        input: String,
    },
}

impl AudioChoice {
    /// The choice's label: `follow`, `program`, `none`, `src:<id>`,
    /// `track:<name>`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Follow => "follow".to_owned(),
            Self::Program => "program".to_owned(),
            Self::Silence => "none".to_owned(),
            Self::Source(id) => format!("src:{id}"),
            Self::Track { name, .. } => format!("track:{name}"),
        }
    }

    fn resolve(&self, bus: &PictureBus) -> AudioSource {
        match self {
            Self::Follow => AudioSource::follow(bus),
            Self::Program => AudioSource::Program,
            Self::Silence => AudioSource::Silence,
            Self::Source(id) => AudioSource::Source(id.clone()),
            Self::Track { name, input } => AudioSource::Track {
                name: name.clone(),
                input: input.clone(),
            },
        }
    }
}

/// The audio an output carries (§5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
enum AudioSource {
    /// The program mix.
    Program,
    /// One source's own clean block with its route gain (silence when it has
    /// no strip).
    Source(String),
    /// The PVW source's own block, resolved each tick.
    Preview,
    /// Silence.
    Silence,
    /// A discrete track's input block, without the route gain.
    Track { name: String, input: String },
}

impl AudioSource {
    fn follow(bus: &PictureBus) -> Self {
        match bus {
            // Clean is the Program picture: it follows the program mix.
            PictureBus::Program | PictureBus::Clean => Self::Program,
            // A routed layout carries its `audio` attribute (§5.1): the
            // program mix by default, silence, or one bound cell's source.
            PictureBus::Layout(layout) => match &layout.body.audio {
                multiview_config::LayoutAudio::None => Self::Silence,
                multiview_config::LayoutAudio::Source(id) => Self::Source(id.clone()),
                _ => Self::Program,
            },
            PictureBus::Preview => Self::Preview,
            PictureBus::Source(id) => Self::Source(id.clone()),
            PictureBus::Cell(binding) => Self::Source(binding.input.clone()),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Program => "program".to_owned(),
            Self::Source(id) => format!("src:{id}"),
            Self::Preview => "preview".to_owned(),
            Self::Silence => "none".to_owned(),
            Self::Track { name, .. } => format!("track:{name}"),
        }
    }
}

/// Encoded packets of one private bus for one fed tick.
struct AudioEvent {
    /// The dispatcher stage the bus was opened on, with its generation.
    key: usize,
    generation: u64,
    packets: Vec<EncodedPacket>,
    watermark: Option<DtsWatermark>,
}

/// How the output's program-audio slot relates to its private bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bind {
    /// The slot reads the shared program stage; the bus is not on air.
    Unbound,
    /// A move to the bus at the start of its next (unstarted) fade waits
    /// for the encoder's `AudioSpecificConfig` (`after`: the video move it
    /// follows, as [`RenditionDispatcher::rebind_audio`] takes it).
    Deferred { after: Option<usize> },
    /// A move to the bus was issued following a video move.
    Gated,
    /// An unconditional move to the bus was issued, not yet applied.
    Requested,
    /// The slot reads the bus.
    Bound,
    /// A move back to the shared program stage at `G'` was issued.
    Returning(u64),
}

impl Bind {
    /// The output reads (or a move toward) this bus.
    const fn on_air(self) -> bool {
        matches!(self, Self::Gated | Self::Requested | Self::Bound)
    }
}

struct Fade {
    xf: TakeCrossfade,
    from: AudioSource,
    to: AudioSource,
}

/// The private encoder's codec configuration as the consumer knows it.
enum ConfigState {
    /// The encoder thread has not reported yet.
    Pending,
    /// The opened encoder's configuration (`None`: it failed to open or has
    /// no configuration record).
    Known(Option<Vec<u8>>),
}

struct AudioEncoder {
    /// The dispatcher's dynamic audio stage.
    key: usize,
    generation: u64,
    /// First sample the bus encodes (a grid boundary).
    start: u64,
    jobs: SyncSender<Vec<f32>>,
    /// The opened encoder's codec configuration (`AudioSpecificConfig`).
    config: Receiver<Option<Vec<u8>>>,
    config_seen: ConfigState,
    failed: Arc<AtomicBool>,
    /// One past the last sample offered to the worker.
    fed: u64,
    /// The opened bit rate: an output never joins an encoder at another one
    /// (its `AudioSpecificConfig` would not show the difference, #151).
    bit_rate: usize,
    /// A private encoder that missed samples cannot be spliced to a peer.
    aligned: bool,
    #[cfg(test)]
    progress: Arc<crate::rendition_workers::WorkerProgress>,
}

impl AudioEncoder {
    fn offer(&mut self, pcm: Vec<f32>, end: u64) -> Fed {
        if self.jobs.try_send(pcm).is_ok() {
            self.fed = end;
            #[cfg(test)]
            self.progress.offered.fetch_add(1, Ordering::Release);
            Fed::Ok
        } else {
            Fed::Failed
        }
    }

    fn retire(self, dispatcher: &mut RenditionDispatcher) {
        let _ = dispatcher.retire_audio_key(self.key);
        self.failed.store(true, Ordering::Release);
        // Drop the sender; never join its worker on the bake consumer.
    }
}

struct PrivateBus {
    encoder: AudioEncoder,
    /// What the bus carries outside a fade.
    current: AudioSource,
    fade: Option<Fade>,
    /// A change requested while `fade` runs: it fades from `fade.to` at the
    /// first grid boundary after `fade` ends (latest wins).
    queued: Option<AudioSource>,
    bind: Bind,
    /// A video take admitted this bus and has not issued its move yet.
    reserved: bool,
    /// One past the last faded sample (the bus start before any fade).
    settled_from: u64,
}

/// A run-scoped, undelayed feed. Encoder settings, PCM input snapshot,
/// cadence and absolute AAC grid are common to the manager. Use the whole
/// source expression: an alias, preview selector or clean track is not a
/// synonym for the source it happens to read in one tick.
struct SteadyBus {
    encoder: AudioEncoder,
    source: AudioSource,
}

impl PrivateBus {
    /// The audio the bus carries once every scheduled change has landed.
    fn target(&self) -> &AudioSource {
        self.queued
            .as_ref()
            .or_else(|| self.fade.as_ref().map(|f| &f.to))
            .unwrap_or(&self.current)
    }
}

/// An audio-only take in flight on one output.
struct Watch {
    fallback_done: Option<u64>,
    /// The grid boundary of its crossfade, once scheduled.
    g: Option<u64>,
    failed: bool,
    /// The output's choice before the take (restored if it does not apply).
    restore: AudioChoice,
}

/// How an audio-only take started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioTakeStart {
    /// The output already carries that audio: applied at once.
    Unchanged,
    /// A crossfade is scheduled; poll [`RoutedAudio::take_progress`].
    Started,
    /// The private bus could not be opened (`encoder-not-ready`).
    Refused,
}

/// Whether an atomic set member's audio change can land at the set's tick
/// (#308 review A-3), asked before the tick is proposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioPrep {
    /// The output already carries that audio: nothing to switch.
    Unchanged,
    /// Its private bus runs, warm, with the program's codec configuration.
    Ready,
    /// The bus's encoder has not reported its configuration yet.
    Pending,
    /// No bus could be opened, it failed, or its configuration differs.
    Failed,
}

/// Progress of an audio-only take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioTakeProgress {
    /// Not yet on air.
    Waiting,
    /// On air from grid boundary `G` (the sample).
    Done(u64),
    /// The bus failed or its move was refused.
    Failed,
}

/// How a scheduled change of an output's audio is bound.
#[derive(Clone, Copy)]
enum Mode {
    /// The output's slot moves onto the bus (if it is not on it) at the
    /// fade's `G`, following the video move to the key (`None`:
    /// unconditional), once the encoder's configuration is known.
    Bind(Option<usize>),
    /// Involuntary route loss: allow a Program splice if a fade cannot open.
    Fallback(Option<usize>),
    /// Only the bus's signal changes (a fade back after a refused move).
    Quiet,
}

#[derive(Clone, Copy)]
enum Change {
    Unchanged,
    Scheduled(Option<u64>),
    Refused,
}

/// Counters of the routed-audio side (monotonic).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioRoutingCounters {
    /// Routed AAC encoders opened, including temporary overlap.
    pub opened: u64,
    /// Routed AAC encoders that failed (encoder, queue full, stalled stage).
    pub failed: u64,
    /// Audio moves refused (`encoder-format-mismatch` or encoder not ready);
    /// the video still moved.
    pub refused: u64,
    /// Crossfades back to the old audio after the video move was refused.
    pub faded_back: u64,
    /// Private buses closed after their output returned to the shared
    /// program stream (§5.2).
    pub returned: u64,
    /// Steps of a passthrough output's source-time audio delay (#344 D2b):
    /// each repeated or skipped at most one AAC frame (1024 samples) of PCM
    /// at an AAC grid boundary.
    pub source_delay_steps: u64,
    /// Grid splices that reused an existing steady AAC encode.
    pub shared_joins: u64,
    /// Involuntary whole-frame Program exits completed without a fade.
    pub emergency_program_cuts: u64,
    /// Attempts to restore automatically routed audio.
    pub retry_attempts: u64,
    /// Automatic recovery targets reached.
    pub retry_recovered: u64,
    /// Outputs with a recovery target pending or in transition.
    pub retry_pending: usize,
}

/// Test observation of routed audio: the PCM handed to the shared program
/// encoder and to each private bus, as `(first sample, interleaved PCM)`.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct AudioTap {
    pub(crate) program: Vec<(u64, Vec<f32>)>,
    pub(crate) private: Vec<(usize, u64, Vec<f32>)>,
    /// Each scheduled crossfade: `(output, G)`.
    pub(crate) moves: Vec<(usize, u64)>,
    /// Each crossfade as `(output, start, length)`.
    pub(crate) fades: Vec<(usize, u64, u64)>,
    /// Each issued return to the shared stream: `(output, G')`.
    pub(crate) returns: Vec<(usize, u64)>,
    /// PCM fed to each output's *staged* bus (#308 review A-4), as
    /// `private`; once promoted, its PCM is recorded in `private`.
    pub(crate) staged: Vec<(usize, u64, Vec<f32>)>,
}

/// Shared [`AudioTap`] (router, handle and test).
#[cfg(test)]
pub(crate) type AudioTapCell = Arc<std::sync::Mutex<AudioTap>>;

struct OutputAudio {
    choice: AudioChoice,
    /// The AAC bit rate this output selected: its private buses open at it.
    bit_rate: usize,
    /// The choice before the pending take's audio was installed (restored
    /// when that take is refused or superseded).
    restore: Option<AudioChoice>,
    /// The pending video take scheduled an audio change: the audio carried
    /// before it (faded back to on refusal).
    pending_change: Option<AudioSource>,
    bus: Option<PrivateBus>,
    /// A steady stage this output currently reads, even while a replacement
    /// private stage primes. `joining` pins a destination until the splice.
    steady: Option<usize>,
    joining: Option<usize>,
    /// An escape to Program without a new PCM queue or encoder.
    program_exit: Option<u64>,
    /// An automatic fallback or recovery, independent of an operator take.
    retry: Option<Retry>,
    /// A passthrough-capable source can change its time mode asynchronously.
    source_time_capable: bool,
    /// An atomic set member's audio change while the output reads `bus`
    /// (#308 review A-4): a second bus carrying the new audio, its slot
    /// move gated on the set's shared decision. `bus` keeps carrying the
    /// old audio untouched until the move lands (then this bus replaces
    /// it); a refused set closes it and nothing fades. At most one.
    staged: Option<Staged>,
    watch: Option<Watch>,
    /// Audio by source time (#344 D2b): while the output is on a
    /// passthrough key, the key's published delay `d` (clamped to
    /// [`MAX_SOURCE_DELAY_TICKS`]) and the source's recent PCM.
    delay: SourceDelay,
    /// A cast HEVC follower: carries its parent's audio, never its own.
    inert: bool,
    /// #1070: a mix-minus return output. Its program is return `index`
    /// (the PCM its own return stage encodes), and every strip in
    /// `excluded` (bus strip ids, aliases resolved) is silence on every
    /// route. Such an output never shares a steady encoder.
    mix_minus: Option<MixMinus>,
    /// Why this return output's carried audio is silence, when it is
    /// (updated each fed tick; logged on change).
    silenced: Option<Silenced>,
}

/// A mix-minus return output's audio identity (#1070 review F1).
struct MixMinus {
    index: usize,
    excluded: Vec<String>,
}

/// Why a mix-minus return output carries silence instead of what its
/// audio label names (operator visibility, #1070 follow-up).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Silenced {
    /// The carried route resolves to a strip the return excludes (the id
    /// as routed: a source, the PVW source, or a track's input).
    Excluded(String),
    /// The return's own PCM is missing or not one tick long: it fails
    /// closed to silence, never to the program.
    NoReturn,
}

impl Silenced {
    /// The wire form: `excluded:<id>` or `no_return`.
    #[must_use]
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Excluded(id) => format!("excluded:{id}"),
            Self::NoReturn => "no_return".to_owned(),
        }
    }

    fn is(&self, other: Option<SilencedBy<'_>>) -> bool {
        match (self, other) {
            (Self::Excluded(a), Some(SilencedBy::Excluded(b))) => a == b,
            (Self::NoReturn, Some(SilencedBy::NoReturn)) => true,
            _ => false,
        }
    }
}

/// [`Silenced`] borrowed for the per-tick comparison (no allocation on a
/// steady tick).
#[derive(Clone, Copy)]
enum SilencedBy<'a> {
    Excluded(&'a str),
    NoReturn,
}

impl SilencedBy<'_> {
    fn owned(self) -> Silenced {
        match self {
            Self::Excluded(id) => Silenced::Excluded(id.to_owned()),
            Self::NoReturn => Silenced::NoReturn,
        }
    }
}

/// Why return `m` carrying `src` is silent this tick, if it is: the routed
/// id (alias resolved to its strip) is excluded, or the Program it reads
/// (its own return) is missing or short.
fn silenced_by<'a>(
    m: &MixMinus,
    src: &'a AudioSource,
    preview: Option<&'a str>,
    aliases: &HashMap<String, String>,
    returns: &[&[f32]],
    program_len: usize,
) -> Option<SilencedBy<'a>> {
    let id = match src {
        AudioSource::Program => {
            let ok = returns
                .get(m.index)
                .is_some_and(|pcm| pcm.len() == program_len);
            return (!ok).then_some(SilencedBy::NoReturn);
        }
        AudioSource::Silence => return None,
        AudioSource::Source(id) => id.as_str(),
        AudioSource::Preview => preview?,
        AudioSource::Track { input, .. } => input.as_str(),
    };
    let strip = aliases.get(id).map_or(id, String::as_str);
    m.excluded
        .iter()
        .any(|x| x == strip || x == id)
        .then_some(SilencedBy::Excluded(id))
}

struct Retry {
    source: AudioSource,
    next: u64,
    after: Option<usize>,
    delay: u64,
}

/// Longest source-time delay applied to a passthrough output's audio, in
/// ticks (the passthrough clock's jitter bound).
pub(crate) const MAX_SOURCE_DELAY_TICKS: u32 = 8;

/// One passthrough output's source-time audio delay (#344 D2b, review
/// R1-M-2/M-4): a bounded, sample-indexed FIFO of the source's interleaved
/// PCM. Output frame `n` is source frame `n - lag`; `lag` follows the
/// target `d` ticks in frames (rational: `d * rate / fps`, rounded), but
/// only on the 1024-sample AAC grid and by at most one AAC frame (1024
/// frames) per grid boundary, so a step repeats or skips at most one AAC
/// frame of PCM there, and the PCM is contiguous everywhere else.
#[derive(Default)]
struct SourceDelay {
    /// The delay to reach, in frames (`None`: not on a passthrough key).
    target: Option<u64>,
    /// The delay applied now, in frames.
    lag: u64,
    /// The source id the FIFO holds.
    source: Option<String>,
    /// Interleaved samples of source frames `end - len .. end`.
    buf: std::collections::VecDeque<f32>,
    /// The absolute frame index after the last pushed frame.
    end: u64,
    channels: usize,
    /// Lag steps taken (each one AAC frame at most).
    steps: u64,
}

/// Largest block (frames) a tick carries in practice (a shed catch-up
/// block at 48 kHz below 12 fps is the only larger one; it is cut).
const MAX_BLOCK_FRAMES: u64 = 4_096;

impl SourceDelay {
    /// The target delay `d` ticks (clamped to [`MAX_SOURCE_DELAY_TICKS`]) in
    /// frames at `rate` / `fps`; `None` clears the FIFO.
    fn set_target(&mut self, ticks: Option<u32>, rate: u32, fps: Rational) {
        let Some(d) = ticks else {
            if self.target.is_some() {
                *self = Self::default();
            }
            return;
        };
        let d = u64::from(d.min(MAX_SOURCE_DELAY_TICKS));
        let (num, den) = (
            u64::try_from(fps.num).unwrap_or(0),
            u64::try_from(fps.den).unwrap_or(0),
        );
        self.target = (num > 0).then(|| {
            let x = d.saturating_mul(u64::from(rate)).saturating_mul(den);
            (x.saturating_add(num / 2)) / num
        });
    }

    /// The target in frames.
    #[cfg(test)]
    const fn target_frames(&self) -> Option<u64> {
        self.target
    }

    /// Frames queued.
    #[cfg(test)]
    fn queued(&self) -> usize {
        self.buf.len() / self.channels.max(1)
    }

    /// The FIFO bound in frames.
    #[cfg(test)]
    #[allow(clippy::unused_self)]
    fn capacity(&self) -> usize {
        usize::try_from(Self::cap_frames()).unwrap_or(usize::MAX)
    }

    fn cap_frames() -> u64 {
        // 8 ticks at the slowest common cadence (23.976) plus one block.
        (u64::from(MAX_SOURCE_DELAY_TICKS) * 48_000 * 1_001).div_ceil(24_000) + MAX_BLOCK_FRAMES
    }

    /// Push the source's `block` (first frame `start`) and return the
    /// delayed block of the same length, or `None` when no delay applies.
    fn delayed(&mut self, id: &str, block: Option<&AudioBlock>, start: u64) -> Option<AudioBlock> {
        let target = self.target?;
        let block = block?;
        let channels = block.format().channel_count().max(1);
        if self.source.as_deref() != Some(id) || self.channels != channels || start != self.end {
            // Another source, a layout change or a hole: start over.
            self.source = Some(id.to_owned());
            self.channels = channels;
            self.buf.clear();
            self.lag = 0;
        }
        let frames = u64::try_from(block.frame_count()).unwrap_or(0);
        self.buf.extend(block.interleaved().iter().copied());
        self.end = start.saturating_add(frames);
        let cap = Self::cap_frames().saturating_mul(u64::try_from(channels).unwrap_or(1));
        while u64::try_from(self.buf.len()).unwrap_or(u64::MAX) > cap {
            self.buf.pop_front();
        }
        let held = u64::try_from(self.buf.len() / channels).unwrap_or(0);
        let first = self.end.saturating_sub(held);
        let mut out = Vec::with_capacity(block.interleaved().len());
        for n in start..self.end {
            if n % AAC_FRAME_SAMPLES == 0 && self.lag != target {
                let step = self.lag.abs_diff(target).min(AAC_FRAME_SAMPLES);
                self.lag = if target > self.lag {
                    self.lag + step
                } else {
                    self.lag - step
                };
                self.steps = self.steps.saturating_add(1);
            }
            let src = n.checked_sub(self.lag).filter(|&s| s >= first);
            match src.and_then(|s| usize::try_from(s - first).ok()) {
                Some(k) => {
                    let at = k * channels;
                    out.extend((0..channels).map(|c| self.buf.get(at + c).copied().unwrap_or(0.0)));
                }
                None => out.extend(std::iter::repeat_n(0.0, channels)),
            }
        }
        AudioBlock::from_interleaved(block.format(), out).ok()
    }
}

struct Staged {
    bus: PrivateBus,
    /// The choice before the set installed its audio (restored when the
    /// staged bus closes without its move landing).
    restore: Option<AudioChoice>,
}

/// One tick's PCM inputs, shared by every bus `feed` feeds.
#[derive(Clone, Copy)]
struct FeedCtx<'a> {
    /// The program PCM this output's Program choice reads: the shared
    /// program block, or a mix-minus output's own return.
    program: &'a [f32],
    /// Bus strips this output must never carry (a mix-minus return's).
    excluded: &'a [String],
    inputs: &'a [(&'a str, &'a AudioBlock)],
    aliases: &'a HashMap<String, String>,
    preview: Option<&'a str>,
    gain: &'a (dyn Fn(&str) -> f32 + Send + Sync),
    frames: usize,
    channels: usize,
    end: u64,
    block_start: u64,
    len: u64,
    program_config: Option<&'a Vec<u8>>,
}

impl FeedCtx<'_> {
    fn pcm_into(&self, source: &AudioSource, out: &mut Vec<f32>) {
        source_pcm_into(
            out,
            source,
            self.program,
            self.excluded,
            self.inputs,
            self.aliases,
            self.preview,
            self.gain,
            self.frames,
            self.channels,
        );
    }
}

/// How one bus's feed went.
enum Fed {
    Ok,
    /// The bus failed (worker, full queue).
    Failed,
    /// Its deferred slot move was refused (format mismatch).
    Refused,
}

/// The demand worker owns the leases. Mark and sweep the distinct names
/// here without allocating a new list or waking the worker on steady ticks.
pub(crate) struct RouteAudioDemand {
    set: multiview_engine::ConsumerSet<multiview_compositor::pipeline::Nv12Image>,
    owners: HashMap<Arc<str>, bool>,
    changed: bool,
}

impl RouteAudioDemand {
    pub(crate) fn new(
        manager: &multiview_engine::DemandManager<multiview_compositor::pipeline::Nv12Image>,
    ) -> Self {
        Self {
            set: manager.consumer_set(
                multiview_engine::ConsumerClass::AudioRoute,
                multiview_engine::Rails::AUDIO,
            ),
            owners: HashMap::new(),
            changed: false,
        }
    }

    fn mark(&mut self, source: &AudioSource) {
        let id = match source {
            AudioSource::Source(id) | AudioSource::Track { input: id, .. } => id,
            AudioSource::Program | AudioSource::Preview | AudioSource::Silence => return,
        };
        if let Some(mark) = self.owners.get_mut(id.as_str()) {
            *mark = true;
        } else {
            self.owners.insert(Arc::from(id.as_str()), true);
            self.changed = true;
        }
    }

    fn publish(&mut self) {
        let count = self.owners.len();
        self.owners.retain(|_, marked| std::mem::take(marked));
        if std::mem::take(&mut self.changed) || self.owners.len() != count {
            let label: Arc<str> = "output-audio".into();
            self.set.publish(
                self.owners
                    .keys()
                    .map(|id| multiview_engine::SetItem {
                        id: Arc::clone(id),
                        label: Arc::clone(&label),
                        size: None,
                    })
                    .collect(),
            );
        }
    }
}

impl Drop for RouteAudioDemand {
    fn drop(&mut self) {
        self.set.publish(Vec::new());
    }
}

/// The routed-audio manager, owned by the router on the bake consumer.
pub(crate) struct RoutedAudio {
    config: AudioEncodeConfig,
    clock: SampleClock,
    cadence: Rational,
    pub(crate) program_config: Option<Vec<u8>>,
    route_gain: RouteGain,
    aliases: Option<ChannelAliases>,
    preview: Option<Arc<SwapCell<Option<Arc<str>>>>>,
    channels: usize,
    outputs: Vec<OutputAudio>,
    steady: HashMap<usize, SteadyBus>,
    feed_tick: u64,
    /// A return output's [`Silenced`] changed since the router last asked
    /// ([`Self::take_silenced_changed`]).
    silenced_changed: bool,
    live_workers: Arc<AtomicUsize>,
    events_tx: SyncSender<AudioEvent>,
    events: Receiver<AudioEvent>,
    dropped: Arc<AtomicU64>,
    counters: AudioRoutingCounters,
    /// Reused per-tick buffers (old, new, mixed) of `feed` (#329 F5).
    scratch: (Vec<f32>, Vec<f32>, Vec<f32>),
    #[cfg(test)]
    pub(crate) tap: Option<AudioTapCell>,
    #[cfg(test)]
    pub(crate) worker_hook: Option<WorkerHook>,
    #[cfg(test)]
    pub(crate) encode_error: Option<Arc<AtomicBool>>,
}

impl RoutedAudio {
    /// The next choice can need an input before its encoder has opened.
    /// Conversely a landed take can still read the previous input in a fade.
    pub(crate) fn publish_demand<'a>(
        &self,
        demand: &mut RouteAudioDemand,
        pending: impl Iterator<Item = (usize, &'a PictureBus, Option<&'a AudioChoice>)>,
    ) {
        for (index, bus, choice) in pending {
            if let Some(output) = self.outputs.get(index).filter(|o| !o.inert) {
                demand.mark(&choice.unwrap_or(&output.choice).resolve(bus));
            }
        }
        for steady in self.steady.values() {
            demand.mark(&steady.source);
        }
        for output in self.outputs.iter().filter(|o| !o.inert) {
            if let Some(source) = &output.pending_change {
                demand.mark(source);
            }
            if let Some(retry) = &output.retry {
                demand.mark(&retry.source);
            }
            for bus in output
                .bus
                .iter()
                .chain(output.staged.iter().map(|s| &s.bus))
            {
                demand.mark(&bus.current);
                if let Some(fade) = &bus.fade {
                    demand.mark(&fade.from);
                    demand.mark(&fade.to);
                }
                if let Some(queued) = &bus.queued {
                    demand.mark(queued);
                }
            }
        }
        demand.publish();
    }

    /// Resolve `media_player` aliases to their player's strip (ADR-M012).
    pub(crate) fn set_aliases(&mut self, aliases: ChannelAliases) {
        self.aliases = Some(aliases);
    }

    /// Test observation: the progress of every private bus encode thread.
    #[cfg(test)]
    pub(crate) fn worker_progress(&self) -> Vec<Arc<crate::rendition_workers::WorkerProgress>> {
        self.outputs
            .iter()
            .flat_map(|o| o.bus.iter().chain(o.staged.iter().map(|s| &s.bus)))
            .map(|b| Arc::clone(&b.encoder.progress))
            .chain(
                self.steady
                    .values()
                    .map(|b| Arc::clone(&b.encoder.progress)),
            )
            .collect()
    }

    pub(crate) fn new(
        outputs: usize,
        config: AudioEncodeConfig,
        cadence: Rational,
        program_config: Option<Vec<u8>>,
        route_gain: RouteGain,
        preview: Option<Arc<SwapCell<Option<Arc<str>>>>>,
    ) -> Self {
        let (events_tx, events) = mpsc::sync_channel(AUDIO_EVENT_QUEUE);
        Self {
            clock: SampleClock::new(config.sample_rate, cadence),
            cadence,
            channels: usize::from(config.channels),
            program_config,
            route_gain,
            aliases: None,
            preview,
            outputs: (0..outputs)
                .map(|_| OutputAudio {
                    choice: AudioChoice::Follow,
                    bit_rate: config.bit_rate,
                    restore: None,
                    pending_change: None,
                    bus: None,
                    steady: None,
                    joining: None,
                    program_exit: None,
                    retry: None,
                    source_time_capable: false,
                    staged: None,
                    watch: None,
                    delay: SourceDelay::default(),
                    inert: false,
                    mix_minus: None,
                    silenced: None,
                })
                .collect(),
            config,
            steady: HashMap::new(),
            feed_tick: 0,
            silenced_changed: false,
            live_workers: Arc::new(AtomicUsize::new(0)),
            events_tx,
            events,
            dropped: Arc::new(AtomicU64::new(0)),
            counters: AudioRoutingCounters::default(),
            scratch: (Vec::new(), Vec::new(), Vec::new()),
            #[cfg(test)]
            tap: None,
            #[cfg(test)]
            worker_hook: None,
            #[cfg(test)]
            encode_error: None,
        }
    }

    /// Mark `output` as mix-minus return `index` leaving out the bus strips
    /// `excluded` (#1070): its Program reads that return's PCM and an
    /// excluded strip is silence on every choice (Source, Preview, Track,
    /// Follow), so no route delivers it.
    pub(crate) fn set_mix_minus(&mut self, output: usize, index: usize, excluded: Vec<String>) {
        if let Some(o) = self.outputs.get_mut(output) {
            o.mix_minus = Some(MixMinus { index, excluded });
        }
    }

    /// Open output `output`'s private buses at `bit_rate` (#151).
    pub(crate) fn set_bit_rate(&mut self, output: usize, bit_rate: usize) {
        if let Some(o) = self.outputs.get_mut(output) {
            o.bit_rate = bit_rate;
        }
    }

    /// Set output `output`'s source-time delay for the coming feed (#344
    /// D2b): `Some(d)` while it is on a passthrough key (clamped to
    /// [`MAX_SOURCE_DELAY_TICKS`]), `None` otherwise (the ring is dropped).
    /// Mark `output` inert: it carries another output's audio (a cast HEVC
    /// follower), so no change, admission or private bus ever applies to it.
    pub(crate) fn set_inert(&mut self, output: usize) {
        if let Some(o) = self.outputs.get_mut(output) {
            o.inert = true;
        }
    }

    pub(crate) fn set_source_delay(&mut self, output: usize, delay: Option<u32>) {
        let (rate, fps) = (self.config.sample_rate, self.cadence);
        if let Some(o) = self.outputs.get_mut(output) {
            o.delay.set_target(delay, rate, fps);
        }
    }

    pub(crate) fn set_source_time_capable(&mut self, output: usize) {
        if let Some(o) = self.outputs.get_mut(output) {
            o.source_time_capable = true;
        }
    }

    pub(crate) fn counters(&self) -> AudioRoutingCounters {
        AudioRoutingCounters {
            retry_pending: self.outputs.iter().filter(|o| o.retry.is_some()).count(),
            ..self.counters
        }
    }

    #[cfg(test)]
    pub(crate) fn audio_thread_count(&self) -> (usize, usize) {
        (self.live_workers.load(Ordering::Acquire), MAX_AUDIO_THREADS)
    }

    pub(crate) fn private_buses(&self) -> usize {
        self.steady.len()
            + self
                .outputs
                .iter()
                .map(|o| usize::from(o.bus.is_some()) + usize::from(o.staged.is_some()))
                .sum::<usize>()
    }

    /// Whether `output` can reuse an encoder for a private transition.
    pub(crate) fn has_private_bus(&self, output: usize) -> bool {
        self.outputs.get(output).is_some_and(|o| o.bus.is_some())
            || self.exclusive_steady(output).is_some()
    }

    /// The output's audio choice.
    pub(crate) fn choice(&self, output: usize) -> AudioChoice {
        self.outputs
            .get(output)
            .map_or(AudioChoice::Follow, |o| o.choice.clone())
    }

    /// Why return output `output` carries silence, when it does (see
    /// [`Silenced::label`]).
    pub(crate) fn silenced(&self, output: usize) -> Option<&Silenced> {
        self.outputs.get(output).and_then(|o| o.silenced.as_ref())
    }

    /// Refresh each return output's [`Silenced`] reason from what it carries
    /// this tick; a change is logged (once, not per tick). Steady ticks
    /// allocate nothing.
    fn update_silenced(&mut self, program_len: usize, returns: &[&[f32]]) {
        if self.outputs.iter().all(|o| o.mix_minus.is_none()) {
            return;
        }
        let preview: Option<Arc<str>> = self.preview.as_ref().and_then(|p| p.load());
        let aliases = self.aliases.as_ref().map(|load| load()).unwrap_or_default();
        for output in 0..self.outputs.len() {
            let Some(o) = self.outputs.get(output) else {
                continue;
            };
            let Some(m) = o.mix_minus.as_ref() else {
                continue;
            };
            let src = self.carried_source(output).unwrap_or(&AudioSource::Program);
            let now = silenced_by(m, src, preview.as_deref(), &aliases, returns, program_len);
            let same = match &o.silenced {
                Some(w) => w.is(now),
                None => now.is_none(),
            };
            if same {
                continue;
            }
            let now = now.map(SilencedBy::owned);
            match &now {
                Some(Silenced::Excluded(id)) => tracing::warn!(
                    output,
                    source = %id,
                    "routing: return output is silent: it carries a source its mix-minus excludes"
                ),
                Some(Silenced::NoReturn) => tracing::warn!(
                    output,
                    "routing: return output is silent: its mix-minus return bus is missing"
                ),
                None => tracing::info!(output, "routing: return output carries audio again"),
            }
            if let Some(o) = self.outputs.get_mut(output) {
                o.silenced = now;
            }
            self.silenced_changed = true;
        }
    }

    /// Whether a return output's [`Silenced`] reason changed since the last
    /// call (the router republishes its readback then).
    pub(crate) fn take_silenced_changed(&mut self) -> bool {
        std::mem::take(&mut self.silenced_changed)
    }

    /// The label of the audio the output carries once every scheduled change
    /// has landed: `program`, `none`, `src:<id>`, `track:<name>`, `preview`.
    pub(crate) fn carried_label(&self, output: usize) -> String {
        self.carried(output).label()
    }

    /// The sources still heard on `output` besides [`Self::carried_label`]:
    /// both ends of a crossfade in flight (the label already names its
    /// destination, or a change queued behind it), by label.
    pub(crate) fn outgoing_labels(&self, output: usize) -> Vec<String> {
        let Some(o) = self.outputs.get(output) else {
            return Vec::new();
        };
        if o.program_exit.is_some() {
            return Vec::new();
        }
        let Some(bus) = o.staged.as_ref().map(|s| &s.bus).or(o.bus.as_ref()) else {
            return Vec::new();
        };
        let target = bus.target().label();
        let mut out: Vec<String> = bus
            .fade
            .iter()
            .flat_map(|f| [f.from.label(), f.to.label()])
            .filter(|l| *l != target)
            .collect();
        out.dedup();
        out
    }

    /// A settled binding, including the default Program path. A scheduled
    /// target is not evidence of a landed binding during fades or splices.
    fn settled_source(&self, output: usize) -> Option<&AudioSource> {
        let o = self.outputs.get(output)?;
        if o.inert || o.staged.is_some() || o.program_exit.is_some() || o.joining.is_some() {
            return None;
        }
        if let Some(bus) = &o.bus {
            if bus.bind != Bind::Bound || bus.fade.is_some() || bus.queued.is_some() {
                return None;
            }
            Some(&bus.current)
        } else if let Some(key) = o.steady {
            Some(&self.steady.get(&key)?.source)
        } else {
            Some(&AudioSource::Program)
        }
    }

    /// Settled flag and discrete track owner, borrowed for the tick scan.
    pub(crate) fn binding(&self, output: usize) -> (bool, Option<&str>) {
        match self.settled_source(output) {
            Some(AudioSource::Track { input, .. }) => (true, Some(input)),
            Some(_) => (true, None),
            None => (false, None),
        }
    }

    fn carried(&self, output: usize) -> AudioSource {
        self.carried_source(output)
            .cloned()
            .unwrap_or(AudioSource::Program)
    }

    fn carried_source(&self, output: usize) -> Option<&AudioSource> {
        self.outputs.get(output).and_then(|o| {
            if o.program_exit.is_some() {
                return None;
            }
            o.staged
                .as_ref()
                .map(|s| &s.bus)
                .or(o.bus.as_ref())
                .map(PrivateBus::target)
                .or_else(|| {
                    o.steady
                        .and_then(|k| self.steady.get(&k))
                        .map(|b| &b.source)
                })
        })
    }

    /// A fingerprint of what the output's program-audio slot carries (or
    /// is moving to): equal fingerprints carry the same audio. No allocation
    /// (ADR-0114 decision 5.4: the cast labels compare it every tick).
    pub(crate) fn carried_fingerprint(&self, output: usize) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match self.carried_source(output) {
            None | Some(AudioSource::Program) => 0_u8.hash(&mut h),
            Some(AudioSource::Source(id)) => (1_u8, id).hash(&mut h),
            Some(AudioSource::Preview) => 2_u8.hash(&mut h),
            Some(AudioSource::Silence) => 3_u8.hash(&mut h),
            Some(AudioSource::Track { name, input }) => (4_u8, name, input).hash(&mut h),
        }
        h.finish()
    }

    /// The content string of what the slot carries (ADR-0114 decision 5.4,
    /// `identity::audio_content`).
    pub(crate) fn carried_content(&self, output: usize) -> String {
        match self.carried(output) {
            AudioSource::Track { name, input } => {
                multiview_control::cast_streams::identity::audio_content("", Some((&name, &input)))
            }
            other => other.label(),
        }
    }

    /// The tick whose sample block contains sample `g`.
    pub(crate) fn tick_of_sample(&self, g: u64) -> u64 {
        let num = u128::from(self.cadence.num.unsigned_abs().max(1));
        let den = u128::from(self.cadence.den.unsigned_abs().max(1));
        let rate = u128::from(self.config.sample_rate.max(1));
        let est = u128::from(g).saturating_mul(num) / rate.saturating_mul(den);
        let mut t = u64::try_from(est).unwrap_or(u64::MAX);
        while t > 0 && self.clock.total_at(t) > g {
            t -= 1;
        }
        while t < u64::MAX && self.clock.total_at(t.saturating_add(1)) <= g {
            t += 1;
        }
        t
    }

    /// Video take admission (before the video move): open the output's
    /// private bus when the take changes its audio and it has none, so it is
    /// warm at `G`. `choice` is the take's explicit audio (`None`: the
    /// output's current choice).
    /// An in-flight emergency exit owns the slot until it lands or is refused.
    pub(crate) fn admit(
        &mut self,
        output: usize,
        target: &PictureBus,
        choice: Option<&AudioChoice>,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let Some(o) = self
            .outputs
            .get(output)
            .filter(|o| !o.inert && o.program_exit.is_none())
        else {
            return;
        };
        let to = choice.unwrap_or(&o.choice).resolve(target);
        let carried = self.carried(output);
        self.cancel_join(output, dispatcher);
        if carried != to {
            self.reclaim_steady(output);
        }
        let total = self.clock.total_at(tick);
        if let Some(bus) = self.outputs.get_mut(output).and_then(|o| o.bus.as_mut()) {
            bus.reserved = true;
            if let Bind::Returning(_) = bus.bind {
                // A return to the shared stream not yet applied: keep the
                // slot on the bus (it still carries the program mix, so the
                // take's fade joins one signal).
                let g = grid_ceil(total.max(bus.encoder.fed), AAC_FRAME_SAMPLES);
                if let Ok(g) = i64::try_from(g) {
                    if dispatcher
                        .rebind_audio(output, Some(bus.encoder.key), g, None)
                        .is_ok()
                    {
                        bus.bind = Bind::Requested;
                    }
                }
            }
            return;
        }
        if carried == to {
            return;
        }
        if self.open(output, tick, carried, dispatcher) {
            if let Some(bus) = self.outputs.get_mut(output).and_then(|o| o.bus.as_mut()) {
                bus.reserved = true;
            }
        }
    }

    /// Whether the output's audio can become `choice` (resolved against its
    /// video `target`) at a set's tick: its private bus (opened by
    /// [`Self::admit`]) must be live and bindable now, so the change never
    /// fails after the other members moved.
    ///
    /// An output that already reads a private bus (#308 review A-4) gets a
    /// **staged** bus instead: opened here at `tick`, carrying the same
    /// audio as the bus on air (both encoders code one signal up to `G`),
    /// warmed like a fresh bus. The set's tick then moves the slot onto it,
    /// gated on the set's shared decision; the bus on air is never touched
    /// before that decision, so a refused set delivers its old audio.
    pub(crate) fn prepare(
        &mut self,
        output: usize,
        target: &PictureBus,
        choice: Option<&AudioChoice>,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) -> AudioPrep {
        let program_config = self.program_config.clone();
        let Some(o) = self.outputs.get(output) else {
            return AudioPrep::Failed;
        };
        if o.inert {
            return AudioPrep::Unchanged;
        }
        if o.program_exit.is_some() {
            return AudioPrep::Failed;
        }
        let to = choice.unwrap_or(&o.choice).resolve(target);
        let Some(bus) = o.bus.as_ref() else {
            return if self.carried(output) == to {
                AudioPrep::Unchanged
            } else {
                AudioPrep::Failed
            };
        };
        if bus.encoder.failed.load(Ordering::Acquire) {
            return AudioPrep::Failed;
        }
        if *bus.target() == to && bus.bind.on_air() {
            self.close_staged(output, false, dispatcher);
            return AudioPrep::Unchanged;
        }
        if !bus.bind.on_air() && !matches!(bus.bind, Bind::Returning(_)) {
            // Not on air: the change moves the slot onto this bus at `G`.
            let Some(bus) = self.outputs.get_mut(output).and_then(|o| o.bus.as_mut()) else {
                return AudioPrep::Failed;
            };
            return Self::bus_ready(bus, program_config.as_ref());
        }
        // On air: stage a second bus once the one on air carries one settled
        // signal (no fade, nothing queued, its slot move landed).
        if bus.bind != Bind::Bound || bus.fade.is_some() || bus.queued.is_some() {
            return AudioPrep::Pending;
        }
        let carried = bus.current.clone();
        let stale = o.staged.as_ref().is_some_and(|s| {
            s.bus.current != carried || s.bus.fade.is_some() || s.bus.bind != Bind::Unbound
        });
        if stale {
            self.close_staged(output, false, dispatcher);
        }
        if self.outputs.get(output).is_some_and(|o| o.staged.is_none()) {
            let Some(bus) = self.spawn_bus(output, tick, carried, dispatcher) else {
                return AudioPrep::Failed;
            };
            if let Some(o) = self.outputs.get_mut(output) {
                o.staged = Some(Staged { bus, restore: None });
            }
        }
        let Some(staged) = self.outputs.get_mut(output).and_then(|o| o.staged.as_mut()) else {
            return AudioPrep::Failed;
        };
        if staged.bus.encoder.failed.load(Ordering::Acquire) {
            return AudioPrep::Failed;
        }
        Self::bus_ready(&mut staged.bus, program_config.as_ref())
    }

    /// A combined take must reserve any encoder it needs before moving video.
    pub(crate) fn move_has_audio_capacity(
        &self,
        output: usize,
        target: &PictureBus,
        choice: Option<&AudioChoice>,
    ) -> bool {
        self.outputs.get(output).is_none_or(|o| {
            o.inert
                || (o.program_exit.is_none()
                    && (o
                        .bus
                        .as_ref()
                        .is_some_and(|b| !b.encoder.failed.load(Ordering::Acquire))
                        || self.carried(output) == choice.unwrap_or(&o.choice).resolve(target)))
        })
    }

    /// Whether `bus` is warm (rule 2: it coded `WARM_FRAMES` before any `G`
    /// it may fade at) and its encoder reported the program's configuration.
    fn bus_ready(bus: &mut PrivateBus, program_config: Option<&Vec<u8>>) -> AudioPrep {
        let warm = bus
            .encoder
            .start
            .saturating_add(WARM_FRAMES.saturating_mul(AAC_FRAME_SAMPLES));
        if bus.encoder.fed < warm {
            return AudioPrep::Pending;
        }
        if matches!(bus.encoder.config_seen, ConfigState::Pending) {
            match bus.encoder.config.try_recv() {
                Ok(cfg) => bus.encoder.config_seen = ConfigState::Known(cfg),
                Err(TryRecvError::Empty) => return AudioPrep::Pending,
                Err(TryRecvError::Disconnected) => {
                    bus.encoder.config_seen = ConfigState::Known(None);
                }
            }
        }
        match &bus.encoder.config_seen {
            ConfigState::Known(Some(c)) if program_config == Some(c) => AudioPrep::Ready,
            _ => AudioPrep::Failed,
        }
    }

    /// Open the output's private bus at the grid boundary at or after
    /// `total_at(tick)`, carrying the signal currently on air.
    fn open(
        &mut self,
        output: usize,
        tick: u64,
        current: AudioSource,
        dispatcher: &mut RenditionDispatcher,
    ) -> bool {
        if self
            .outputs
            .get(output)
            .is_none_or(|o| o.bus.is_some() || o.inert)
        {
            return false;
        }
        let Some(bus) = self.spawn_bus(output, tick, current, dispatcher) else {
            return false;
        };
        let Some(o) = self.outputs.get_mut(output) else {
            return false;
        };
        o.bus = Some(bus);
        true
    }

    /// Start one private bus for `output` (its dispatcher stage and encode thread) at
    /// the grid boundary at or after `total_at(tick)`, carrying `current`.
    fn spawn_bus(
        &mut self,
        output: usize,
        tick: u64,
        current: AudioSource,
        dispatcher: &mut RenditionDispatcher,
    ) -> Option<PrivateBus> {
        let start = grid_ceil(self.clock.total_at(tick), AAC_FRAME_SAMPLES);
        let start_i64 = i64::try_from(start).ok()?;
        let config = AudioEncodeConfig {
            bit_rate: self.outputs.get(output)?.bit_rate,
            ..self.config.clone()
        };
        let bit_rate = config.bit_rate;
        let Some(permit) = WorkerPermit::acquire(&self.live_workers) else {
            self.counters.refused = self.counters.refused.saturating_add(1);
            return None;
        };
        let Ok((key, generation)) = dispatcher.add_audio_key() else {
            self.counters.refused = self.counters.refused.saturating_add(1);
            return None;
        };
        let failed = Arc::new(AtomicBool::new(false));
        let (config_tx, config_rx) = mpsc::sync_channel(1);
        #[cfg(test)]
        let progress = Arc::new(crate::rendition_workers::WorkerProgress::default());
        let spawned = spawn_bus_worker(
            BusWorker {
                config,
                start: start_i64,
                stage: (key, generation),
                events: self.events_tx.clone(),
                config_tx,
                dropped: Arc::clone(&self.dropped),
                #[cfg(test)]
                hook: self.worker_hook.clone(),
                #[cfg(test)]
                encode_error: self.encode_error.clone(),
                #[cfg(test)]
                progress: Arc::clone(&progress),
            },
            Arc::clone(&failed),
            permit,
        );
        let Ok(jobs) = spawned else {
            let _ = dispatcher.retire_audio_key(key);
            self.counters.failed = self.counters.failed.saturating_add(1);
            return None;
        };
        self.counters.opened = self.counters.opened.saturating_add(1);
        Some(PrivateBus {
            encoder: AudioEncoder {
                key,
                generation,
                start,
                jobs,
                config: config_rx,
                config_seen: ConfigState::Pending,
                failed,
                fed: start,
                bit_rate,
                aligned: true,
                #[cfg(test)]
                progress,
            },
            current,
            fade: None,
            queued: None,
            bind: Bind::Unbound,
            reserved: false,
            settled_from: start,
        })
    }

    /// Schedule a staged bus's change to `to` at `move_tick`'s grid
    /// boundary, its slot move gated on the video move to `after`. Returns
    /// `false` (the staged bus closed, the choice restored) when refused.
    fn schedule_staged(
        &mut self,
        output: usize,
        to: &AudioSource,
        move_tick: u64,
        after: Option<usize>,
        dispatcher: &mut RenditionDispatcher,
    ) -> bool {
        let len = take_fade_len(&self.clock, move_tick);
        let at = self.clock.total_at(move_tick);
        let program_config = self.program_config.clone();
        let Some(st) = self.outputs.get_mut(output).and_then(|o| o.staged.as_mut()) else {
            return false;
        };
        let bus = &mut st.bus;
        let warm = bus
            .encoder
            .start
            .saturating_add(WARM_FRAMES.saturating_mul(AAC_FRAME_SAMPLES));
        let at_g = grid_ceil(at.max(warm).max(bus.encoder.fed), AAC_FRAME_SAMPLES);
        if bus.current != *to {
            bus.fade = Some(Fade {
                xf: TakeCrossfade { start: at_g, len },
                from: bus.current.clone(),
                to: to.clone(),
            });
        }
        bus.bind = Bind::Deferred { after };
        if !Self::try_bind(output, bus, program_config.as_ref(), dispatcher) {
            self.counters.refused = self.counters.refused.saturating_add(1);
            tracing::info!(output, "routing: staged audio move refused");
            self.close_staged(output, true, dispatcher);
            return false;
        }
        #[cfg(test)]
        if let Some(Ok(mut t)) = self.tap.as_ref().map(|t| t.lock()) {
            t.moves.push((output, at_g));
        }
        true
    }

    /// Close the output's staged bus without its move landing: its stage is
    /// retired (a move toward it is dropped), the bus on air keeps its
    /// audio; `restore` restores the choice the set installed.
    fn close_staged(&mut self, output: usize, restore: bool, dispatcher: &mut RenditionDispatcher) {
        let Some(o) = self.outputs.get_mut(output) else {
            return;
        };
        let Some(st) = o.staged.take() else {
            return;
        };
        if restore {
            if let Some(old) = st.restore {
                o.choice = old;
                o.restore = None;
            }
        }
        st.bus.encoder.retire(dispatcher);
    }

    /// A take supersedes an opportunistic join, not the stage now on air.
    fn cancel_join(&mut self, output: usize, dispatcher: &mut RenditionDispatcher) {
        // Dispatcher events can apply a splice before the router drains its
        // outcomes. Do not retire the stage an output already reads.
        if self.finish_join(output, dispatcher) {
            return;
        }
        if let Some(key) = self.outputs.get_mut(output).and_then(|o| o.joining.take()) {
            dispatcher.cancel_audio_rebind(output, Some(key));
            self.retire_unused_steady(key, dispatcher);
        }
    }

    fn finish_join(&mut self, output: usize, dispatcher: &mut RenditionDispatcher) -> bool {
        let Some(o) = self.outputs.get_mut(output) else {
            return false;
        };
        if o.joining.is_none() || o.joining != dispatcher.audio_slot_key(output) {
            return false;
        }
        o.steady = o.joining.take();
        if let Some(old) = o.bus.take() {
            old.encoder.retire(dispatcher);
        }
        self.counters.shared_joins = self.counters.shared_joins.saturating_add(1);
        true
    }

    /// An exclusive steady encoder can become private again without a splice
    /// or a new worker. A stage pinned by a pending join is not exclusive.
    fn reclaim_steady(&mut self, output: usize) {
        let Some(key) = self.exclusive_steady(output) else {
            return;
        };
        if let (Some(bus), Some(o)) = (self.steady.remove(&key), self.outputs.get_mut(output)) {
            o.steady = None;
            o.bus = Some(PrivateBus {
                settled_from: bus.encoder.fed,
                encoder: bus.encoder,
                current: bus.source,
                fade: None,
                queued: None,
                bind: Bind::Bound,
                reserved: false,
            });
        }
    }

    fn exclusive_steady(&self, output: usize) -> Option<usize> {
        let key = self
            .outputs
            .get(output)
            .filter(|o| o.bus.is_none())
            .and_then(|o| o.steady)?;
        if self
            .outputs
            .iter()
            .enumerate()
            .any(|(i, o)| o.joining == Some(key) || (i != output && o.steady == Some(key)))
        {
            return None;
        }
        Some(key)
    }

    /// Last-resort Program exit: splice whole AAC frames without a new
    /// encoder. This can be a content step, but never changes another reader.
    fn exit_to_program(
        &mut self,
        output: usize,
        tick: u64,
        after: Option<usize>,
        dispatcher: &mut RenditionDispatcher,
    ) -> Change {
        let g = grid_ceil(self.clock.total_at(tick), AAC_FRAME_SAMPLES);
        let Some(o) = self.outputs.get_mut(output).filter(|o| o.steady.is_some()) else {
            return Change::Refused;
        };
        let Ok(at) = i64::try_from(g) else {
            return Change::Refused;
        };
        if dispatcher.rebind_audio(output, None, at, after).is_err() {
            return Change::Refused;
        }
        o.program_exit = Some(g);
        Change::Scheduled(Some(g))
    }

    pub(crate) fn unreserve(&mut self, output: usize) {
        if let Some(bus) = self.outputs.get_mut(output).and_then(|o| o.bus.as_mut()) {
            bus.reserved = false;
        }
    }

    fn retire_unused_steady(&mut self, key: usize, dispatcher: &mut RenditionDispatcher) {
        if self
            .outputs
            .iter()
            .any(|o| o.steady == Some(key) || o.joining == Some(key))
        {
            return;
        }
        if let Some(bus) = self.steady.remove(&key) {
            bus.encoder.retire(dispatcher);
        }
    }

    /// The router issued the output's video move at move tick `move_tick`
    /// (or a fallback landed): the output's audio follows its choice
    /// resolved against `target`. `choice = Some(c)` installs a take's
    /// explicit audio with the move (restored if the move is refused).
    ///
    /// `after_video = Some(k)`: the router just issued a video move to key
    /// `k`; the audio slot moves only once it is applied (the dispatcher
    /// drops it if the video move is refused or superseded: the audio never
    /// switches while the video stays). `None` for a video change that
    /// already happened (a fallback landing).
    pub(crate) fn follow(
        &mut self,
        output: usize,
        target: &PictureBus,
        choice: Option<AudioChoice>,
        move_tick: u64,
        after_video: Option<usize>,
        dispatcher: &mut RenditionDispatcher,
    ) -> bool {
        let before = self.carried(output);
        let Some(o) = self.outputs.get_mut(output) else {
            return false;
        };
        if let Some(c) = choice {
            let old = std::mem::replace(&mut o.choice, c);
            if after_video.is_some() {
                o.restore = Some(old);
            }
        }
        if let Some(bus) = o.bus.as_mut() {
            bus.reserved = false;
        }
        let to = o.choice.resolve(target);
        if o.staged.is_some() {
            // The bus on air is untouched until the set lands the slot move.
            if let (Some(st), Some(old)) = (o.staged.as_mut(), o.restore.clone()) {
                st.restore = Some(old);
            }
            return self.schedule_staged(output, &to, move_tick, after_video, dispatcher);
        }
        let changed = self.change(output, &to, move_tick, Mode::Bind(after_video), dispatcher);
        if let (Change::Scheduled(_), Some(_)) = (changed, after_video) {
            if let Some(o) = self.outputs.get_mut(output) {
                o.pending_change = Some(before);
            }
        }
        !matches!(changed, Change::Refused)
    }

    /// The output's video fell back to `target` without a take: an explicit
    /// choice stays, `Follow` follows the new video (never undone).
    pub(crate) fn fallback(
        &mut self,
        output: usize,
        target: &PictureBus,
        move_tick: u64,
        after_video: Option<usize>,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let Some(o) = self.outputs.get(output) else {
            return;
        };
        let to = o.choice.resolve(target);
        if to == AudioSource::Program && o.program_exit.is_some() {
            return;
        }
        if let Some(o) = self.outputs.get_mut(output) {
            if o.retry.as_ref().is_some_and(|r| r.source != to) {
                o.retry = None;
            }
        }
        if !matches!(
            self.change(
                output,
                &to,
                move_tick,
                Mode::Fallback(after_video),
                dispatcher
            ),
            Change::Unchanged
        ) {
            self.schedule_retry(output, to, move_tick, after_video);
        }
    }

    /// The output's video move was applied: the take's audio stays.
    pub(crate) fn video_applied(&mut self, output: usize, target: &PictureBus) {
        if let Some(o) = self.outputs.get_mut(output) {
            o.restore = None;
            o.pending_change = None;
            if o.retry
                .as_ref()
                .is_some_and(|r| r.source != o.choice.resolve(target))
            {
                o.retry = None;
            }
        }
    }

    /// The video move of a take whose audio was already scheduled was
    /// refused (or superseded), or a pending video take ended without a
    /// move: the take's audio choice is restored, and audio already
    /// scheduled fades back to the old audio (never a step).
    pub(crate) fn video_refused(
        &mut self,
        output: usize,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        // A staged change (review A-4) never reached the output: close it;
        // the bus on air carried the old audio throughout, nothing fades.
        self.close_staged(output, true, dispatcher);
        let Some(o) = self.outputs.get_mut(output) else {
            return;
        };
        if let Some(old) = o.restore.take() {
            o.choice = old;
        }
        let back = o.pending_change.take();
        let Some(bus) = o.bus.as_mut() else {
            return;
        };
        bus.reserved = false;
        // The dispatcher dropped (or drops at its next drain) an audio move
        // gated on the refused video move: the output reads the shared stage.
        if matches!(bus.bind, Bind::Gated | Bind::Deferred { after: Some(_) }) {
            let reads_bus = dispatcher.audio_slot_key(output) == Some(bus.encoder.key);
            bus.bind = if reads_bus {
                Bind::Bound
            } else {
                Bind::Unbound
            };
        }
        let Some(back) = back else {
            return;
        };
        let started = bus
            .fade
            .as_ref()
            .is_some_and(|f| f.xf.start < bus.encoder.fed);
        if started || bus.fade.is_none() {
            self.counters.faded_back = self.counters.faded_back.saturating_add(1);
            tracing::info!(output, "routing: video move refused; audio fades back");
        }
        let _ = self.change(output, &back, tick, Mode::Quiet, dispatcher);
    }

    /// Adopt an audio-only take at drain tick `tick`: the output's choice
    /// becomes `choice`, resolved against its current video `bus`.
    pub(crate) fn take_audio(
        &mut self,
        output: usize,
        choice: AudioChoice,
        bus: &PictureBus,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) -> AudioTakeStart {
        let Some(o) = self
            .outputs
            .get_mut(output)
            .filter(|o| o.program_exit.is_none())
        else {
            return AudioTakeStart::Refused;
        };
        // A superseded audio take never applied: restore what was on air.
        let restore = o
            .watch
            .take()
            .map_or_else(|| o.choice.clone(), |w| w.restore);
        o.choice = choice;
        let to = o.choice.resolve(bus);
        match self.change(output, &to, tick, Mode::Bind(None), dispatcher) {
            Change::Unchanged => {
                if let Some(o) = self.outputs.get_mut(output) {
                    o.retry = None;
                }
                AudioTakeStart::Unchanged
            }
            Change::Refused => {
                if let Some(o) = self.outputs.get_mut(output) {
                    o.choice = restore;
                }
                AudioTakeStart::Refused
            }
            Change::Scheduled(g) => {
                if let Some(o) = self.outputs.get_mut(output) {
                    o.retry = None;
                    o.watch = Some(Watch {
                        fallback_done: None,
                        g,
                        failed: false,
                        restore,
                    });
                }
                AudioTakeStart::Started
            }
        }
    }

    /// Progress of the output's audio-only take.
    pub(crate) fn take_progress(&self, output: usize) -> AudioTakeProgress {
        let Some(o) = self.outputs.get(output) else {
            return AudioTakeProgress::Failed;
        };
        let Some(w) = o.watch.as_ref() else {
            return AudioTakeProgress::Failed;
        };
        if w.failed {
            return AudioTakeProgress::Failed;
        }
        if let Some(g) = w.fallback_done {
            return AudioTakeProgress::Done(g);
        }
        if o.program_exit.is_some() {
            return AudioTakeProgress::Waiting;
        }
        let Some(bus) = o.bus.as_ref() else {
            return AudioTakeProgress::Failed;
        };
        match w.g {
            Some(g) if bus.encoder.fed > g && bus.bind == Bind::Bound => AudioTakeProgress::Done(g),
            _ => AudioTakeProgress::Waiting,
        }
    }

    /// The audio-only take ended. `applied = false` (refused, superseded by a
    /// video take): the old choice is restored and the audio fades back.
    pub(crate) fn finish_take(
        &mut self,
        output: usize,
        applied: bool,
        bus: &PictureBus,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let Some(o) = self.outputs.get_mut(output) else {
            return;
        };
        let Some(w) = o.watch.take() else {
            return;
        };
        if applied {
            return;
        }
        o.choice = w.restore;
        if o.program_exit.is_some() {
            return;
        }
        let to = o.choice.resolve(bus);
        let _ = self.change(output, &to, tick, Mode::Quiet, dispatcher);
    }

    fn prepare_change(
        &mut self,
        output: usize,
        to: &AudioSource,
        tick: u64,
        mode: Mode,
        dispatcher: &mut RenditionDispatcher,
    ) -> Result<(), Change> {
        if self.outputs.get(output).is_some_and(|o| o.inert) {
            return Err(Change::Unchanged);
        }
        if self
            .outputs
            .get(output)
            .is_some_and(|o| o.program_exit.is_some())
        {
            return Err(if *to == AudioSource::Program {
                Change::Unchanged
            } else {
                Change::Refused
            });
        }
        // A staged change (review A-4) already heading to `to` stands; any
        // other change supersedes it (at most one staged bus per output).
        let staged_to = self
            .outputs
            .get(output)
            .and_then(|o| o.staged.as_ref())
            .map(|s| s.bus.target() == to);
        if staged_to == Some(true) {
            return Err(Change::Unchanged);
        }
        if staged_to.is_some() {
            self.close_staged(output, false, dispatcher);
        }
        self.cancel_join(output, dispatcher);
        if self.carried(output) != *to {
            self.reclaim_steady(output);
        }
        let has_bus = self.outputs.get(output).is_some_and(|o| o.bus.is_some());
        if !has_bus {
            let current = self.carried(output);
            if *to == current || matches!(mode, Mode::Quiet) {
                return Err(Change::Unchanged);
            }
            if !self.open(output, tick, current, dispatcher) {
                if let (AudioSource::Program, Mode::Fallback(after)) = (to, mode) {
                    return Err(self.exit_to_program(output, tick, after, dispatcher));
                }
                return Err(Change::Refused);
            }
        }
        Ok(())
    }

    /// Schedule the output's audio to become `to` from the drain/move tick
    /// `tick`: a crossfade of one tick of samples at the first grid boundary
    /// `G >= max(total_at(tick), warm, fed)`; while a fade runs, queued after
    /// it; a fade not yet started is replaced (latest wins).
    fn change(
        &mut self,
        output: usize,
        to: &AudioSource,
        tick: u64,
        mode: Mode,
        dispatcher: &mut RenditionDispatcher,
    ) -> Change {
        if let Err(result) = self.prepare_change(output, to, tick, mode, dispatcher) {
            return result;
        }
        let len = take_fade_len(&self.clock, tick);
        let at = self.clock.total_at(tick);
        let program_config = self.program_config.clone();
        let Some(bus) = self.outputs.get_mut(output).and_then(|o| o.bus.as_mut()) else {
            return Change::Refused;
        };
        if bus.encoder.failed.load(Ordering::Acquire) {
            if let (AudioSource::Program, Mode::Fallback(after)) = (to, mode) {
                if self.outputs.get(output).is_some_and(|o| o.steady.is_some()) {
                    self.close(output, dispatcher);
                    return self.exit_to_program(output, tick, after, dispatcher);
                }
            }
            return Change::Refused;
        }
        // The slot must move onto the bus unless the bus is (moving) on
        // air, or the output keeps the program mix the shared stage carries.
        let stays_on_program = *to == AudioSource::Program && *bus.target() == AudioSource::Program;
        let needs_bind = !(matches!(mode, Mode::Quiet) || bus.bind.on_air() || stays_on_program);
        if bus.target() == to && !needs_bind {
            return Change::Unchanged;
        }
        let running = bus
            .fade
            .as_ref()
            .is_some_and(|f| f.xf.start < bus.encoder.fed);
        let mut g = None;
        let mut landed = None;
        if running {
            // Never two overlapping fades: from the running fade's target,
            // at the first grid boundary after it ends (`feed`).
            let target = bus.fade.as_ref().map(|f| (f.to.clone(), f.xf.start));
            bus.queued = (target.as_ref().map(|t| &t.0) != Some(to)).then(|| to.clone());
            if bus.queued.is_none() {
                // Back to the running fade's target: that fade's G.
                landed = target.map(|t| t.1);
            }
        } else {
            let from = match bus.fade.take() {
                Some(f) => f.from,
                None => bus.current.clone(),
            };
            bus.queued = None;
            bus.current = from.clone();
            if from != *to {
                // Rule 2: the bus coded the old signal for WARM_FRAMES
                // before G and G lies after everything already fed.
                let warm = bus
                    .encoder
                    .start
                    .saturating_add(WARM_FRAMES.saturating_mul(AAC_FRAME_SAMPLES));
                let at_g = grid_ceil(at.max(warm).max(bus.encoder.fed), AAC_FRAME_SAMPLES);
                bus.fade = Some(Fade {
                    xf: TakeCrossfade { start: at_g, len },
                    from,
                    to: to.clone(),
                });
                g = Some(at_g);
            }
        }
        if let Mode::Bind(after) | Mode::Fallback(after) = mode {
            if needs_bind {
                bus.bind = Bind::Deferred { after };
                if !Self::try_bind(output, bus, program_config.as_ref(), dispatcher) {
                    self.counters.refused = self.counters.refused.saturating_add(1);
                    tracing::info!(
                        output,
                        "routing: audio move refused (encoder-format-mismatch or encoder not ready)"
                    );
                    self.close(output, dispatcher);
                    return Change::Refused;
                }
            }
        }
        #[cfg(test)]
        if let (Some(tap), Some(g)) = (self.tap.as_ref(), g) {
            if let Ok(mut t) = tap.lock() {
                t.moves.push((output, g));
            }
        }
        if g.is_none() && !running {
            // The bus already carries `to` once its pending changes are
            // dropped: nothing fades.
            return Change::Unchanged;
        }
        Change::Scheduled(g.or(landed))
    }

    /// Resolve a `Deferred` binding once the encoder's configuration is
    /// known: the slot moves onto the bus at its next fade's `G` (or the next
    /// grid boundary). Returns `false` when the move is refused (format
    /// mismatch, or the dispatcher refused it).
    fn try_bind(
        output: usize,
        bus: &mut PrivateBus,
        program_config: Option<&Vec<u8>>,
        dispatcher: &mut RenditionDispatcher,
    ) -> bool {
        let Bind::Deferred { after } = bus.bind else {
            return true;
        };
        if matches!(bus.encoder.config_seen, ConfigState::Pending) {
            match bus.encoder.config.try_recv() {
                Ok(cfg) => bus.encoder.config_seen = ConfigState::Known(cfg),
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => {
                    bus.encoder.config_seen = ConfigState::Known(None);
                }
            }
        }
        // AudioSpecificConfig identity (§5.2): byte for byte.
        let same = matches!(
            &bus.encoder.config_seen,
            ConfigState::Known(Some(c)) if program_config == Some(c)
        );
        if !same {
            return false;
        }
        let g = match bus.fade.as_ref() {
            Some(f) if f.xf.start >= bus.encoder.fed => f.xf.start,
            _ => grid_ceil(bus.encoder.fed, AAC_FRAME_SAMPLES),
        };
        let Ok(g) = i64::try_from(g) else {
            return false;
        };
        if dispatcher
            .rebind_audio(output, Some(bus.encoder.key), g, after)
            .is_err()
        {
            return false;
        }
        bus.bind = if after.is_some() {
            Bind::Gated
        } else {
            Bind::Requested
        };
        true
    }

    fn finish_program_exit(
        &mut self,
        output_index: usize,
        key: Option<usize>,
        dispatcher: &mut RenditionDispatcher,
    ) -> bool {
        let Some(o) = self.outputs.get_mut(output_index) else {
            return false;
        };
        if let Some(g) = o
            .program_exit
            .filter(|_| key.is_none() && dispatcher.audio_slot_key(output_index).is_none())
        {
            o.program_exit = None;
            if let Some(w) = o.watch.as_mut() {
                w.fallback_done = Some(g);
            }
            if let Some(old) = o.steady.take() {
                self.retire_unused_steady(old, dispatcher);
            }
            self.counters.returned = self.counters.returned.saturating_add(1);
            self.counters.emergency_program_cuts =
                self.counters.emergency_program_cuts.saturating_add(1);
            return true;
        }
        false
    }

    /// A dispatcher move outcome for routed audio.
    pub(crate) fn on_outcome(
        &mut self,
        outcome: &MoveOutcome,
        dispatcher: &mut RenditionDispatcher,
    ) {
        match *outcome {
            MoveOutcome::AudioApplied {
                output_index, key, ..
            } => {
                if self.finish_join(output_index, dispatcher)
                    || self.finish_program_exit(output_index, key, dispatcher)
                {
                    return;
                }
                let Some(o) = self.outputs.get_mut(output_index) else {
                    return;
                };
                if key.is_some() && o.bus.as_ref().is_some_and(|b| key == Some(b.encoder.key)) {
                    if let Some(old) = o.steady.take() {
                        self.retire_unused_steady(old, dispatcher);
                    }
                }
                let promoted = self.outputs.get(output_index).is_some_and(|o| {
                    o.staged
                        .as_ref()
                        .is_some_and(|s| key == Some(s.bus.encoder.key))
                });
                if promoted {
                    // The set's decision landed the staged move (review
                    // A-4): the staged bus becomes the output's bus; the old
                    // one, read by nobody now, closes.
                    let Some(o) = self.outputs.get_mut(output_index) else {
                        return;
                    };
                    let Some(mut st) = o.staged.take() else {
                        return;
                    };
                    st.bus.bind = Bind::Bound;
                    o.restore = None;
                    o.pending_change = None;
                    if let Some(old) = o.bus.replace(st.bus) {
                        old.encoder.retire(dispatcher);
                    }
                    if let Some(old) = o.steady.take() {
                        self.retire_unused_steady(old, dispatcher);
                    }
                    return;
                }
                let Some(bus) = self
                    .outputs
                    .get_mut(output_index)
                    .and_then(|o| o.bus.as_mut())
                else {
                    return;
                };
                match key {
                    Some(k) if k == bus.encoder.key => bus.bind = Bind::Bound,
                    None if matches!(bus.bind, Bind::Returning(_)) => {
                        // Back on the shared program stream (§5.2).
                        self.counters.returned = self.counters.returned.saturating_add(1);
                        self.close(output_index, dispatcher);
                    }
                    _ => {}
                }
            }
            MoveOutcome::AudioRefused { output_index } => {
                if self
                    .outputs
                    .get(output_index)
                    .is_some_and(|o| o.joining.is_some())
                {
                    self.cancel_join(output_index, dispatcher);
                    return;
                }
                // A staged move dropped (its gating video move refused or
                // superseded): the staged bus closes, nothing changed.
                let staged_gated = self
                    .outputs
                    .get(output_index)
                    .and_then(|o| o.staged.as_ref())
                    .is_some_and(|s| matches!(s.bus.bind, Bind::Gated | Bind::Requested));
                if staged_gated {
                    self.close_staged(output_index, true, dispatcher);
                    return;
                }
                let Some(o) = self.outputs.get_mut(output_index) else {
                    return;
                };
                if o.program_exit.take().is_some() {
                    if let Some(w) = o.watch.as_mut() {
                        w.failed = true;
                    }
                    return;
                }
                if let Some(bus) = o.bus.as_mut() {
                    if matches!(bus.bind, Bind::Gated | Bind::Requested) {
                        bus.bind = Bind::Unbound;
                        if let Some(w) = o.watch.as_mut() {
                            w.failed = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Feed one tick of PCM to every private bus (and staged bus). `program`
    /// is the post-loudnorm program block; `inputs` the per-source clean
    /// blocks of the same mix. Never blocks: a full queue fails that bus
    /// alone.
    pub(crate) fn feed(
        &mut self,
        tick: u64,
        program: &AudioBlock,
        inputs: &[(&str, &AudioBlock)],
        returns: &[&[f32]],
        dispatcher: &mut RenditionDispatcher,
    ) {
        self.feed_tick = tick;
        self.finish_retries(dispatcher);
        self.retry_audio(tick, dispatcher);
        self.update_silenced(program.interleaved().len(), returns);
        let frames = program.frame_count();
        if frames == 0
            || (self.steady.is_empty()
                && self
                    .outputs
                    .iter()
                    .all(|o| o.bus.is_none() && o.staged.is_none()))
        {
            return;
        }
        let end = self.clock.total_at(tick.saturating_add(1));
        let preview: Option<Arc<str>> = self.preview.as_ref().and_then(|p| p.load());
        let program_config = self.program_config.clone();
        let aliases = self.aliases.as_ref().map(|load| load()).unwrap_or_default();
        let gain = Arc::clone(&self.route_gain);
        let ctx = FeedCtx {
            program: program.interleaved(),
            excluded: &[],
            inputs,
            aliases: &aliases,
            preview: preview.as_deref(),
            gain: &*gain,
            frames,
            channels: self.channels,
            end,
            block_start: end.saturating_sub(u64::try_from(frames).unwrap_or(u64::MAX)),
            len: take_fade_len(&self.clock, tick),
            program_config: program_config.as_ref(),
        };
        let failed_steady: Vec<_> = self
            .steady
            .values_mut()
            .filter_map(|b| {
                let failed = matches!(Self::feed_steady(b, &ctx, &mut self.scratch.2), Fed::Failed);
                failed.then_some(b.encoder.key)
            })
            .collect();
        for key in failed_steady {
            self.fail_steady(key, dispatcher);
        }
        self.feed_private(&ctx, returns, dispatcher);
        self.settle(dispatcher);
        self.finish_retries(dispatcher);
        self.share_settled(dispatcher);
    }

    /// One tick of silence when some return output's PCM is missing or
    /// short (it fails closed to silence, never to the program); else empty.
    fn return_silence(&self, ctx: &FeedCtx<'_>, returns: &[&[f32]]) -> Vec<f32> {
        let needed = self.outputs.iter().any(|o| {
            o.mix_minus.as_ref().is_some_and(|m| {
                returns
                    .get(m.index)
                    .is_none_or(|pcm| pcm.len() != ctx.program.len())
            })
        });
        if needed {
            vec![0.0; ctx.program.len()]
        } else {
            Vec::new()
        }
    }

    fn feed_private(
        &mut self,
        ctx: &FeedCtx<'_>,
        returns: &[&[f32]],
        dispatcher: &mut RenditionDispatcher,
    ) {
        let mut failed = Vec::new();
        let mut refused = Vec::new();
        let mut staged_failed = Vec::new();
        // A return whose PCM is missing or short fails closed to silence,
        // never to the program (#1070 review F1).
        let silence = self.return_silence(ctx, returns);
        for (output, o) in self.outputs.iter_mut().enumerate() {
            // Only a return output with a live bus clones its (at most a few
            // ids) exclusion; every other output reads the shared context.
            let excluded: Vec<String>;
            let own;
            let ctx = if let Some(m) = o
                .mix_minus
                .as_ref()
                .filter(|_| o.bus.is_some() || o.staged.is_some())
            {
                excluded = m.excluded.clone();
                own = FeedCtx {
                    program: return_pcm(m, ctx, returns, &silence),
                    excluded: &excluded,
                    ..*ctx
                };
                &own
            } else {
                ctx
            };
            // Audio by source time (#344 D2b): a passthrough output's own
            // source is read `d` ticks back from its bounded ring.
            let delayed = Self::delay_source(o, ctx.inputs, ctx.block_start, &mut self.counters);
            let swapped: Vec<(&str, &AudioBlock)>;
            let ctx_delayed;
            let ctx = if let Some((id, block)) = delayed.as_ref() {
                swapped = ctx
                    .inputs
                    .iter()
                    .map(|(i, b)| {
                        if *i == id.as_str() {
                            (*i, block)
                        } else {
                            (*i, *b)
                        }
                    })
                    .collect();
                ctx_delayed = FeedCtx {
                    inputs: &swapped,
                    ..*ctx
                };
                &ctx_delayed
            } else {
                ctx
            };
            if let Some(bus) = o.bus.as_mut() {
                let fed = Self::feed_bus(
                    output,
                    bus,
                    o.watch.as_mut(),
                    ctx,
                    &mut self.scratch,
                    dispatcher,
                    #[cfg(test)]
                    self.tap.as_ref().map(|t| (t, false)),
                );
                match fed {
                    Fed::Ok => {}
                    Fed::Failed => failed.push(output),
                    Fed::Refused => refused.push(output),
                }
            }
            if let Some(st) = o.staged.as_mut() {
                let fed = Self::feed_bus(
                    output,
                    &mut st.bus,
                    None,
                    ctx,
                    &mut self.scratch,
                    dispatcher,
                    #[cfg(test)]
                    self.tap.as_ref().map(|t| (t, true)),
                );
                if !matches!(fed, Fed::Ok) {
                    staged_failed.push(output);
                }
            }
        }
        for output in refused {
            self.counters.refused = self.counters.refused.saturating_add(1);
            if let Some(w) = self.outputs.get_mut(output).and_then(|o| o.watch.as_mut()) {
                w.failed = true;
            }
            self.close(output, dispatcher);
        }
        for output in failed {
            self.fail(output, dispatcher);
        }
        for output in staged_failed {
            self.fail_staged(output, dispatcher);
        }
    }

    fn feed_steady(bus: &mut SteadyBus, ctx: &FeedCtx<'_>, scratch: &mut Vec<f32>) -> Fed {
        if bus.encoder.failed.load(Ordering::Acquire) || ctx.block_start > bus.encoder.fed {
            return Fed::Failed;
        }
        if ctx.end <= bus.encoder.fed {
            return Fed::Ok;
        }
        ctx.pcm_into(&bus.source, scratch);
        let skip = usize::try_from(bus.encoder.fed - ctx.block_start).unwrap_or(usize::MAX);
        let Some(pcm) = scratch.get(skip.saturating_mul(ctx.channels)..) else {
            return Fed::Failed;
        };
        bus.encoder.offer(pcm.to_vec(), ctx.end)
    }

    pub(crate) fn has_audio_work(&self) -> bool {
        self.private_buses() != 0 || self.outputs.iter().any(|o| o.retry.is_some())
    }

    fn schedule_retry(
        &mut self,
        output: usize,
        source: AudioSource,
        tick: u64,
        after: Option<usize>,
    ) {
        if let Some(o) = self.outputs.get_mut(output).filter(|o| !o.inert) {
            o.retry = Some(Retry {
                source,
                next: tick.saturating_add(RETRY_TICKS),
                after,
                delay: RETRY_TICKS,
            });
        }
    }

    fn retry_audio(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        for output in 0..self.outputs.len() {
            let due = self.outputs.get(output).is_some_and(|o| {
                o.watch.is_none()
                    && o.restore.is_none()
                    && o.program_exit.is_none()
                    && o.pending_change.is_none()
                    && o.staged.is_none()
                    && o.bus.as_ref().is_none_or(|b| {
                        !b.reserved
                            && !matches!(
                                b.bind,
                                Bind::Deferred { .. } | Bind::Requested | Bind::Gated
                            )
                    })
                    && o.retry.as_ref().is_some_and(|r| r.next <= tick)
            });
            if !due {
                continue;
            }
            let Some(r) = self.outputs.get_mut(output).and_then(|o| o.retry.take()) else {
                continue;
            };
            if let Some(key) = r
                .after
                .filter(|_| r.after != dispatcher.video_slot_key(output))
            {
                if dispatcher.video_rebind_pending(output, key) {
                    self.schedule_retry(output, r.source, tick, r.after);
                }
                continue;
            }
            self.counters.retry_attempts = self.counters.retry_attempts.saturating_add(1);
            let result = self.change(output, &r.source, tick, Mode::Fallback(None), dispatcher);
            if matches!(result, Change::Unchanged) {
                self.counters.retry_recovered = self.counters.retry_recovered.saturating_add(1);
            } else if let Some(o) = self.outputs.get_mut(output) {
                let delay = r.delay.saturating_mul(2).min(MAX_RETRY_TICKS);
                o.retry = Some(Retry {
                    next: tick.saturating_add(delay),
                    delay,
                    after: None,
                    ..r
                });
            }
        }
    }

    fn finish_retries(&mut self, dispatcher: &RenditionDispatcher) {
        for (output, o) in self.outputs.iter_mut().enumerate() {
            let Some(r) = o.retry.as_ref() else { continue };
            if r.after
                .is_some_and(|key| dispatcher.video_slot_key(output) != Some(key))
            {
                continue;
            }
            let active = dispatcher.audio_slot_key(output);
            let source = match active {
                None if o.program_exit.is_none() => Some(&AudioSource::Program),
                Some(key) => self.steady.get(&key).map(|b| &b.source).or_else(|| {
                    o.bus
                        .as_ref()
                        .filter(|b| b.encoder.key == key && b.fade.is_none())
                        .map(|b| &b.current)
                }),
                None => None,
            };
            if source == Some(&r.source) {
                o.retry = None;
                self.counters.retry_recovered = self.counters.retry_recovered.saturating_add(1);
            }
        }
    }

    /// The delayed source block of a passthrough output (#344 D2b): its
    /// current source read `d` ticks back from its ring, `None` when no
    /// delay applies (not on a key, a fade in progress, another source).
    fn delay_source(
        o: &mut OutputAudio,
        inputs: &[(&str, &AudioBlock)],
        block_start: u64,
        counters: &mut AudioRoutingCounters,
    ) -> Option<(String, AudioBlock)> {
        let before = o.delay.steps;
        let delayed = o
            .bus
            .as_ref()
            .and_then(|bus| match (&bus.current, &bus.fade) {
                (AudioSource::Source(id), None) if o.delay.target.is_some() => {
                    let block = inputs.iter().find(|(i, _)| *i == id).map(|(_, b)| *b);
                    let id = id.clone();
                    o.delay.delayed(&id, block, block_start).map(|b| (id, b))
                }
                _ => None,
            });
        counters.source_delay_steps = counters
            .source_delay_steps
            .saturating_add(o.delay.steps.saturating_sub(before));
        delayed
    }

    /// Feed one tick of PCM to one bus (its fade, queued change and
    /// deferred slot move advanced). Never blocks.
    #[allow(clippy::too_many_lines)] // One per-bus feed state machine.
    fn feed_bus(
        output: usize,
        bus: &mut PrivateBus,
        mut watch: Option<&mut Watch>,
        ctx: &FeedCtx<'_>,
        scratch: &mut (Vec<f32>, Vec<f32>, Vec<f32>),
        dispatcher: &mut RenditionDispatcher,
        #[cfg(test)] tap: Option<(&AudioTapCell, bool)>,
    ) -> Fed {
        let (end, block_start, len) = (ctx.end, ctx.block_start, ctx.len);
        if bus.encoder.failed.load(Ordering::Acquire) {
            return Fed::Failed;
        }
        if let Bind::Deferred { .. } = bus.bind {
            if !Self::try_bind(output, bus, ctx.program_config, dispatcher) {
                return Fed::Refused;
            }
            // Still unknown: hold the old signal (both encoders code it)
            // until the slot can move; the fade starts later.
            if let (Bind::Deferred { .. }, Some(f)) = (bus.bind, bus.fade.as_mut()) {
                if f.xf.start >= bus.encoder.fed && f.xf.start < end {
                    f.xf.start = grid_ceil(end, AAC_FRAME_SAMPLES);
                    if let Some(w) = watch.as_deref_mut() {
                        w.g = Some(f.xf.start);
                    }
                }
            }
        }
        if end <= bus.encoder.start {
            return Fed::Ok;
        }
        let from = bus.encoder.start.max(block_start).max(bus.encoder.fed);
        if from >= end {
            return Fed::Ok;
        }
        let skip = usize::try_from(from.saturating_sub(block_start)).unwrap_or(usize::MAX);
        let ch = ctx.channels;
        let (old, new, out) = (&mut scratch.0, &mut scratch.1, &mut scratch.2);
        out.clear();
        match bus.fade.as_ref() {
            Some(fade) => {
                ctx.pcm_into(&fade.from, old);
                ctx.pcm_into(&fade.to, new);
                fade.xf.mix_into(old, new, ch, block_start, out);
                #[cfg(test)]
                if fade.xf.start >= from && fade.xf.start < end {
                    if let Some(Ok(mut t)) = tap.map(|t| t.0.lock()) {
                        t.fades.push((output, fade.xf.start, fade.xf.len));
                    }
                }
            }
            None => ctx.pcm_into(&bus.current, out),
        }
        // The one per-tick allocation: the job crosses to the bus's encode
        // thread by value.
        let tail = out.get(skip.saturating_mul(ch)..).map(<[f32]>::to_vec);
        let Some(tail) = tail else {
            return Fed::Ok;
        };
        if tail.is_empty() {
            return Fed::Ok;
        }
        #[cfg(test)]
        if let Some((cell, staged)) = tap {
            if let Ok(mut t) = cell.lock() {
                let rec = (output, from, tail.clone());
                if staged {
                    t.staged.push(rec);
                } else {
                    t.private.push(rec);
                }
            }
        }
        bus.encoder.aligned &= block_start <= bus.encoder.fed;
        let ended = bus
            .fade
            .as_ref()
            .filter(|f| end >= f.xf.end())
            .map(|f| f.xf.end());
        if let Some(fade_end) = ended {
            if let Some(f) = bus.fade.take() {
                bus.current = f.to;
            }
            bus.settled_from = fade_end;
            if let Some(next) = bus.queued.take() {
                if next != bus.current {
                    let g = grid_ceil(fade_end.max(end), AAC_FRAME_SAMPLES);
                    bus.fade = Some(Fade {
                        xf: TakeCrossfade { start: g, len },
                        from: bus.current.clone(),
                        to: next,
                    });
                    if let Some(w) = watch.filter(|w| w.g.is_none()) {
                        w.g = Some(g);
                    }
                    #[cfg(test)]
                    if let Some(Ok(mut t)) = tap.map(|t| t.0.lock()) {
                        t.moves.push((output, g));
                    }
                }
            }
        }
        bus.encoder.offer(tail, end)
    }

    /// Return idle buses to the shared program stream (§5.2) and close buses
    /// nobody reads.
    fn settle(&mut self, dispatcher: &mut RenditionDispatcher) {
        let mut close = Vec::new();
        for (output, o) in self.outputs.iter_mut().enumerate() {
            let Some(bus) = o.bus.as_mut() else {
                continue;
            };
            let busy = bus.reserved
                || bus.fade.is_some()
                || bus.queued.is_some()
                || o.watch.is_some()
                || o.pending_change.is_some()
                || o.staged.is_some();
            if busy {
                continue;
            }
            match bus.bind {
                // Never on air and nothing scheduled: nobody hears it.
                Bind::Unbound => close.push(output),
                Bind::Bound
                    if bus.current == AudioSource::Program
                        && bus.encoder.fed.saturating_sub(bus.settled_from)
                            >= RETURN_AFTER_SAMPLES =>
                {
                    // Both encoders coded the identical program PCM for at
                    // least 4 frames: move back at the next grid boundary.
                    let g = grid_ceil(bus.encoder.fed, AAC_FRAME_SAMPLES);
                    let Ok(g_i64) = i64::try_from(g) else {
                        continue;
                    };
                    if dispatcher.rebind_audio(output, None, g_i64, None).is_ok() {
                        bus.bind = Bind::Returning(g);
                        #[cfg(test)]
                        if let Some(Ok(mut t)) = self.tap.as_ref().map(|t| t.lock()) {
                            t.returns.push((output, g));
                        }
                    }
                }
                _ => {}
            }
        }
        for output in close {
            self.close(output, dispatcher);
        }
    }

    /// Keep transitions private. Promote a settled encoder only if another
    /// settled, compatible output can use it. Promotion changes ownership,
    /// not the original output's dispatcher subscription.
    fn share_settled(&mut self, dispatcher: &mut RenditionDispatcher) {
        let eligible = |o: &OutputAudio, b: &PrivateBus| {
            // A return output's PCM depends on its own exclusion set: it
            // never shares (#1070 review F1).
            o.mix_minus.is_none()
                && b.bind == Bind::Bound
                && b.current != AudioSource::Program
                && !(matches!(b.current, AudioSource::Source(_)) && o.source_time_capable)
                && o.delay.target.is_none()
                && b.encoder.aligned
                && !b.encoder.failed.load(Ordering::Acquire)
                && !b.reserved
                && b.fade.is_none()
                && b.queued.is_none()
                && o.watch.is_none()
                && o.restore.is_none()
                && o.pending_change.is_none()
                && o.staged.is_none()
                && o.steady.is_none()
                && o.joining.is_none()
                && b.encoder.fed.saturating_sub(b.settled_from) >= RETURN_AFTER_SAMPLES
        };
        let compatible = |a: &AudioEncoder, b: &AudioEncoder| {
            a.fed == b.fed
                && a.bit_rate == b.bit_rate
                && matches!((&a.config_seen, &b.config_seen),
                    (ConfigState::Known(Some(a)), ConfigState::Known(Some(b))) if a == b)
        };
        for output in 0..self.outputs.len() {
            let Some(o) = self.outputs.get(output) else {
                continue;
            };
            let Some(bus) = o.bus.as_ref().filter(|b| eligible(o, b)) else {
                continue;
            };
            let existing = self.steady.values().find(|s| {
                s.source == bus.current
                    && compatible(&s.encoder, &bus.encoder)
                    && !s.encoder.failed.load(Ordering::Acquire)
                    && !dispatcher.is_audio_key_failed(s.encoder.key)
            });
            let Ok(g) = i64::try_from(grid_ceil(bus.encoder.fed, AAC_FRAME_SAMPLES)) else {
                continue;
            };
            let (key, promote) = if let Some(s) = existing {
                (s.encoder.key, None)
            } else {
                let Some((peer, b)) =
                    self.outputs
                        .iter()
                        .enumerate()
                        .skip(output + 1)
                        .find_map(|(i, o)| {
                            let b = o.bus.as_ref()?;
                            (eligible(o, b)
                                && b.current == bus.current
                                && compatible(&b.encoder, &bus.encoder))
                            .then_some((i, b))
                        })
                else {
                    continue;
                };
                (b.encoder.key, Some(peer))
            };
            if dispatcher.rebind_audio(output, Some(key), g, None).is_err() {
                continue;
            }
            if let Some(peer) = promote {
                if let Some(o) = self.outputs.get_mut(peer) {
                    if let Some(b) = o.bus.take() {
                        self.steady.insert(
                            key,
                            SteadyBus {
                                encoder: b.encoder,
                                source: b.current,
                            },
                        );
                        o.steady = Some(key);
                    }
                }
            }
            if let Some(o) = self.outputs.get_mut(output) {
                o.joining = Some(key);
            }
        }
    }

    /// Record the block handed to the shared program encoder for `tick`.
    #[cfg(test)]
    pub(crate) fn tap_program(&self, tick: u64, program: &AudioBlock) {
        if let Some(tap) = self.tap.as_ref() {
            let end = self.clock.total_at(tick.saturating_add(1));
            let frames = u64::try_from(program.frame_count()).unwrap_or(0);
            if let Ok(mut t) = tap.lock() {
                t.program
                    .push((end.saturating_sub(frames), program.interleaved().to_vec()));
            }
        }
    }

    /// Dispatch the private buses' encoded packets (before the base drain).
    ///
    /// # Errors
    /// A genuine (non-admission) dispatcher fault.
    pub(crate) fn drain<D: WindowDelivery>(
        &mut self,
        dispatcher: &mut RenditionDispatcher,
        delivery: &mut D,
    ) -> Result<(), DispatchError> {
        while let Ok(event) = self.events.try_recv() {
            // The event names its stage by (key, generation): the
            // dispatcher stages it only while that slot still carries this
            // generation (a reused slot drops it, counted).
            let Some(key) = self
                .outputs
                .iter()
                .flat_map(|o| o.bus.iter().chain(o.staged.iter().map(|s| &s.bus)))
                .map(|b| &b.encoder)
                .chain(self.steady.get(&event.key).map(|b| &b.encoder))
                .find(|b| b.generation == event.generation && b.key == event.key)
                .map(|b| b.key)
            else {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if let Err(e) = dispatcher.dispatch_dynamic_audio(
                key,
                event.generation,
                event.packets,
                event.watermark,
                false,
                Instant::now(),
                delivery,
            ) {
                if !matches!(e, DispatchError::Admission { .. }) {
                    return Err(e);
                }
            }
        }
        // A stage the dispatcher failed (stall, watchdog) fails its bus.
        let gone: Vec<usize> = self
            .outputs
            .iter()
            .enumerate()
            .filter_map(|(i, o)| {
                o.bus
                    .as_ref()
                    .filter(|b| dispatcher.is_audio_key_failed(b.encoder.key))
                    .map(|_| i)
            })
            .collect();
        for output in gone {
            self.fail(output, dispatcher);
        }
        let gone_staged: Vec<usize> = self
            .outputs
            .iter()
            .enumerate()
            .filter_map(|(i, o)| {
                o.staged
                    .as_ref()
                    .filter(|s| dispatcher.is_audio_key_failed(s.bus.encoder.key))
                    .map(|_| i)
            })
            .collect();
        for output in gone_staged {
            self.fail_staged(output, dispatcher);
        }
        let gone_steady: Vec<_> = self
            .steady
            .keys()
            .copied()
            .filter(|&key| dispatcher.is_audio_key_failed(key))
            .collect();
        for key in gone_steady {
            self.fail_steady(key, dispatcher);
        }
        Ok(())
    }

    fn fail_steady(&mut self, key: usize, dispatcher: &mut RenditionDispatcher) {
        let Some(bus) = self.steady.remove(&key) else {
            return;
        };
        self.counters.failed = self.counters.failed.saturating_add(1);
        tracing::warn!(
            key,
            "routing: steady audio bus failed; subscribers fall back"
        );
        for output in 0..self.outputs.len() {
            if self
                .outputs
                .get(output)
                .is_some_and(|o| o.joining == Some(key))
            {
                self.finish_join(output, dispatcher);
            }
        }
        for o in &mut self.outputs {
            if o.steady == Some(key) {
                o.steady = None;
                // The dispatcher retires the failed key onto Program. Keep
                // any gated exit alive until its disposition is known; its
                // desired audio is Program, not the lost shared source.
                if o.program_exit.is_none()
                    && o.bus.is_none()
                    && o.staged.is_none()
                    && o.retry.is_none()
                {
                    o.retry = Some(Retry {
                        source: bus.source.clone(),
                        next: self.feed_tick.saturating_add(RETRY_TICKS),
                        after: None,
                        delay: RETRY_TICKS,
                    });
                }
            }
            if o.joining == Some(key) {
                o.joining = None;
            }
        }
        bus.encoder.retire(dispatcher);
        for output in 0..self.outputs.len() {
            if self.outputs.get(output).is_some_and(|o| o.steady.is_none()) {
                self.finish_program_exit(output, None, dispatcher);
            }
        }
    }

    fn fail(&mut self, output: usize, dispatcher: &mut RenditionDispatcher) {
        self.counters.failed = self.counters.failed.saturating_add(1);
        tracing::warn!(
            output,
            "routing: the output's audio bus failed; it returns to the program mix"
        );
        if let Some(o) = self.outputs.get_mut(output) {
            if let Some(w) = o.watch.as_mut() {
                w.failed = true;
            }
            o.pending_change = None;
        }
        self.close(output, dispatcher);
    }

    /// The output's staged bus failed before its move landed: it closes
    /// alone; the bus on air keeps the old audio (the set's move of this
    /// output's audio is dropped, so the set refuses as a whole).
    fn fail_staged(&mut self, output: usize, dispatcher: &mut RenditionDispatcher) {
        self.counters.failed = self.counters.failed.saturating_add(1);
        tracing::warn!(output, "routing: the output's staged audio bus failed");
        self.close_staged(output, true, dispatcher);
    }

    /// Retire the bus's stage and close its input (the thread finishes and
    /// ends on its own; never joined here). The output's slot returns to the
    /// shared program stage (the dispatcher's `AudioFallback`). A staged bus
    /// closes with it.
    fn close(&mut self, output: usize, dispatcher: &mut RenditionDispatcher) {
        self.cancel_join(output, dispatcher);
        self.close_staged(output, true, dispatcher);
        if let Some(bus) = self.outputs.get_mut(output).and_then(|o| o.bus.take()) {
            bus.encoder.retire(dispatcher);
        }
    }

    /// End of run: close every bus (never joins).
    pub(crate) fn shutdown(&mut self, dispatcher: &mut RenditionDispatcher) {
        for output in 0..self.outputs.len() {
            self.close(output, dispatcher);
        }
        for (_, bus) in self.steady.drain() {
            bus.encoder.retire(dispatcher);
        }
        while self.events.try_recv().is_ok() {}
    }
}

/// A mix-minus return output's Program PCM for this tick: its own return,
/// or `silence` when that return is missing or not one tick long (#1070
/// review F1: fail closed, never the program).
fn return_pcm<'a>(
    m: &MixMinus,
    ctx: &FeedCtx<'a>,
    returns: &[&'a [f32]],
    silence: &'a [f32],
) -> &'a [f32] {
    returns
        .get(m.index)
        .copied()
        .filter(|pcm| pcm.len() == ctx.program.len())
        .unwrap_or(silence)
}

/// One tick of `src` as interleaved PCM of exactly `frames` frames.
#[cfg(test)]
fn source_pcm(
    src: &AudioSource,
    program: &AudioBlock,
    inputs: &[(&str, &AudioBlock)],
    preview: Option<&str>,
    gain: &(dyn Fn(&str) -> f32 + Send + Sync),
    frames: usize,
    channels: usize,
) -> Vec<f32> {
    let mut out = Vec::new();
    source_pcm_into(
        &mut out,
        src,
        program.interleaved(),
        &[],
        inputs,
        &HashMap::new(),
        preview,
        gain,
        frames,
        channels,
    );
    out
}

/// One tick of `src` into `out` (cleared first; its capacity is reused).
#[allow(clippy::too_many_arguments)] // reason: one tick's inputs; called per bus per tick.
fn source_pcm_into(
    out: &mut Vec<f32>,
    src: &AudioSource,
    program: &[f32],
    excluded: &[String],
    inputs: &[(&str, &AudioBlock)],
    aliases: &HashMap<String, String>,
    preview: Option<&str>,
    gain: &(dyn Fn(&str) -> f32 + Send + Sync),
    frames: usize,
    channels: usize,
) {
    let len = frames.saturating_mul(channels);
    out.clear();
    // (input id, route gain applied?)
    let (id, gained) = match src {
        AudioSource::Program => {
            out.extend_from_slice(program);
            return;
        }
        AudioSource::Silence => {
            out.resize(len, 0.0);
            return;
        }
        AudioSource::Source(id) => (Some(id.as_str()), true),
        AudioSource::Preview => (preview, true),
        AudioSource::Track { input, .. } => (Some(input.as_str()), false),
    };
    out.resize(len, 0.0);
    // The route gain keys on the id as routed (an alias may carry its own
    // route); the strip is the player's when the id is an alias (ADR-M012).
    let block = id.and_then(|id| {
        let strip = aliases.get(id).map_or(id, String::as_str);
        // A mix-minus return never carries an excluded strip, by any route
        // (alias, preview selector or discrete track): silence (#1070).
        if excluded.iter().any(|x| x == strip || x == id) {
            return None;
        }
        inputs
            .iter()
            .find(|(i, _)| *i == strip)
            .map(|(_, b)| (if gained { gain(id) } else { 1.0 }, *b))
    });
    if let Some((g, block)) = block {
        // input_tracks blocks are pre-gain (the mixer applies the program
        // gain): the route gain/mute is applied here, exactly once (never to
        // a discrete track, which carries its input's clean block as the
        // discrete-track encode does). A block shorter than the tick (a shed
        // catch-up) is aligned to its end.
        let src = block.interleaved();
        let offset = len.saturating_sub(src.len());
        for (dst, s) in out.iter_mut().skip(offset).zip(src) {
            *dst = s * g;
        }
    }
}

/// What a private bus's encode thread needs.
struct BusWorker {
    config: AudioEncodeConfig,
    start: i64,
    stage: (usize, u64),
    events: SyncSender<AudioEvent>,
    config_tx: SyncSender<Option<Vec<u8>>>,
    dropped: Arc<AtomicU64>,
    #[cfg(test)]
    hook: Option<WorkerHook>,
    #[cfg(test)]
    encode_error: Option<Arc<AtomicBool>>,
    #[cfg(test)]
    progress: Arc<crate::rendition_workers::WorkerProgress>,
}

/// The private bus's encode thread: open the AAC encoder on the global grid,
/// publish its `AudioSpecificConfig`, encode each tick's PCM, drop the priming
/// packet (never delivered, §5.2), and send packets + a proven watermark.
fn spawn_bus_worker(
    worker: BusWorker,
    failed: Arc<AtomicBool>,
    permit: WorkerPermit,
) -> std::io::Result<SyncSender<Vec<f32>>> {
    let (jobs_tx, jobs) = mpsc::sync_channel::<Vec<f32>>(PRIVATE_AUDIO_QUEUE);
    std::thread::Builder::new()
        .name("routing-audio".to_owned())
        .spawn_as(multiview_clocksys::ThreadClass::OnAir, move || {
            let _permit = permit;
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                bus_worker(&worker, &jobs, &failed)
            }));
            if !matches!(run, Ok(true)) {
                failed.store(true, Ordering::Release);
            }
        })?;
    Ok(jobs_tx)
}

struct WorkerPermit(Arc<AtomicUsize>);

impl WorkerPermit {
    fn acquire(live: &Arc<AtomicUsize>) -> Option<Self> {
        // Exactly one producer acquires permits. Only workers decrement.
        if live.load(Ordering::Acquire) >= MAX_AUDIO_THREADS {
            return None;
        }
        live.fetch_add(1, Ordering::AcqRel);
        Some(Self(Arc::clone(live)))
    }
}

impl Drop for WorkerPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Counts one processed job on drop (test observation, #461).
#[cfg(test)]
struct JobDone<'a>(&'a crate::rendition_workers::WorkerProgress);

#[cfg(test)]
impl Drop for JobDone<'_> {
    fn drop(&mut self) {
        self.0.done.fetch_add(1, Ordering::Release);
    }
}

/// Returns `false` on an encoder failure or a lost event.
fn bus_worker(w: &BusWorker, jobs: &Receiver<Vec<f32>>, stop: &AtomicBool) -> bool {
    let (key, generation) = w.stage;
    let Ok(mut encoder) = AudioRenditionEncoder::starting_at_sample(&w.config, w.start) else {
        let _ = w.config_tx.try_send(None);
        return false;
    };
    let _ = w
        .config_tx
        .try_send(encoder.codec_params().codec_config_bytes());
    let channels = usize::from(w.config.channels).max(1);
    let frame = encoder.frame_samples().unwrap_or(1024);
    #[cfg(test)]
    let mut job_index = 0_u64;
    while let Ok(pcm) = jobs.recv() {
        if stop.load(Ordering::Acquire) {
            return true;
        }
        // Install the guard before invoking the fault injection hook, so a
        // panic still releases a test harness waiting on this job.
        #[cfg(test)]
        let _done = JobDone(&w.progress);
        #[cfg(test)]
        {
            if let Some(hook) = w.hook.as_ref() {
                hook(job_index);
            }
            job_index += 1;
        }
        #[cfg(test)]
        let frames = if w
            .encode_error
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            pcm.len() / channels + 1 // Fail the encoder's input-length check.
        } else {
            pcm.len() / channels
        };
        #[cfg(not(test))]
        let frames = pcm.len() / channels;
        let Ok(mut packets) = encoder.encode_interleaved(&pcm, frames) else {
            return false;
        };
        packets.retain(|p| p.dts().is_some_and(|d| d >= w.start));
        let watermark = packets.last().and_then(EncodedPacket::pts).and_then(|pts| {
            crate::rendition_workers::next_frame_lower_bound_ns(pts, frame, w.config.sample_rate)
        });
        if packets.is_empty() && watermark.is_none() {
            continue;
        }
        if w.events
            .try_send(AudioEvent {
                key,
                generation,
                packets,
                watermark,
            })
            .is_err()
        {
            w.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    }
    true
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use multiview_audio::cadence::SampleClock;
    use multiview_audio::format::AudioFormat;
    use multiview_audio::ChannelLayout;

    fn block(v: f32, frames: usize) -> AudioBlock {
        AudioBlock::from_interleaved(
            AudioFormat::new(48_000, ChannelLayout::Stereo),
            vec![v; frames * 2],
        )
        .unwrap()
    }

    /// `n` as an exact f32 (test ramps stay below 2^24).
    fn exact(n: u64) -> f32 {
        f32::from(u16::try_from(n % 65_536).unwrap())
            + 65_536.0 * f32::from(u8::try_from(n / 65_536).unwrap())
    }

    /// A ramp: sample frame `n` (both channels) carries the value `n`.
    fn ramp(start: u64, frames: usize) -> AudioBlock {
        let v: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let x = exact(start + u64::try_from(i).unwrap());
                [x, x]
            })
            .collect();
        AudioBlock::from_interleaved(AudioFormat::new(48_000, ChannelLayout::Stereo), v).unwrap()
    }

    /// Drive `ticks` ticks of a ramp at 30000/1001 (1601/1602-frame
    /// blocks) through `delay`, with the target `d(t)`; returns per output
    /// frame (value, absolute frame index) for frames after `skip` ticks.
    fn drive(
        delay: &mut SourceDelay,
        ticks: u64,
        d: impl Fn(u64) -> Option<u32>,
    ) -> Vec<(f32, u64)> {
        let fps = Rational::new(30_000, 1_001);
        let clock = SampleClock::new(48_000, fps);
        let mut out = Vec::new();
        for t in 0..ticks {
            let start = clock.total_at(t);
            let frames = usize::try_from(clock.total_at(t + 1) - start).unwrap();
            delay.set_target(d(t), 48_000, fps);
            let block = ramp(start, frames);
            let got = delay.delayed("cam", Some(&block), start).unwrap();
            assert_eq!(got.frame_count(), frames, "tick {t}: frames preserved");
            for (i, f) in got.interleaved().chunks(2).enumerate() {
                assert_eq!(f[0], f[1]);
                out.push((f[0], start + u64::try_from(i).unwrap()));
            }
        }
        out
    }

    /// Review R1-M-2: at a constant delay the output is the source's PCM,
    /// contiguous, exactly `d` ticks of frames (rational: 1601/1602-frame
    /// ticks at 30000/1001) behind, for thousands of ticks; the FIFO is
    /// bounded.
    #[test]
    fn passthrough_source_delay_is_a_contiguous_sample_fifo() {
        let mut delay = SourceDelay::default();
        let out = drive(&mut delay, 3_000, |_| Some(3));
        // 3 ticks at 30000/1001 and 48 kHz: 4804.8 -> 4805 frames.
        let lag = 4_805_u64;
        // After the ramp-in steps, every frame is exactly `lag` behind.
        let settled = out
            .iter()
            .position(|&(v, n)| n >= lag && (v - exact(n - lag)).abs() < 0.5)
            .expect("settles");
        assert!(settled < 48_000, "ramp-in within 1 s: {settled}");
        for &(v, n) in &out[settled..] {
            let want = exact(n - lag);
            assert_eq!(v, want, "frame {n}: contiguous, {lag} behind");
        }
        assert!(delay.queued() <= delay.capacity());
        // The clamp: d is never above MAX_SOURCE_DELAY_TICKS.
        let mut d8 = SourceDelay::default();
        d8.set_target(Some(1000), 48_000, Rational::new(30_000, 1_001));
        assert_eq!(d8.target_frames(), Some(12_813), "8 ticks of frames");
    }

    /// Review R1-M-4: a step in `d` lands only on the 1024-sample AAC grid,
    /// at most one 1024-frame repeat or skip per grid boundary, and the PCM
    /// is contiguous between steps.
    #[test]
    fn passthrough_source_delay_steps_on_the_aac_grid() {
        let mut delay = SourceDelay::default();
        let out = drive(&mut delay, 900, |t| Some(if t < 400 { 3 } else { 2 }));
        // From one second in (the ramp-in from silence is done).
        let mut steps = Vec::new();
        for w in out[48_000..].windows(2) {
            let (a, b) = (w[0], w[1]);
            if (b.0 - a.0 - 1.0).abs() > 0.5 {
                steps.push((b.1, b.0 - a.0 - 1.0));
            }
        }
        assert_ne!(steps.len(), 0, "the step happened");
        for &(n, jump) in &steps {
            assert_eq!(n % AAC_FRAME_SAMPLES, 0, "step at frame {n} on the grid");
            assert!(jump.abs() <= 1024.0, "one block at most: {jump}");
        }
        // 3 -> 2 ticks is 1601-1602 frames: two grid steps (skips).
        let late: Vec<_> = steps.iter().filter(|s| s.0 > 400 * 1601).collect();
        assert_eq!(late.len(), 2, "{late:?}");
        assert!(late.iter().all(|s| s.1 > 0.0), "skips when d shrinks");
    }

    #[test]
    fn source_pcm_applies_the_route_gain_once_and_silences_a_missing_strip() {
        let program = block(0.5, 1920);
        let a = block(0.25, 1920);
        let inputs = [("a", &a)];
        let gain: &(dyn Fn(&str) -> f32 + Send + Sync) = &|id| if id == "a" { 0.5 } else { 1.0 };
        let pcm =
            |s: AudioSource, pv: Option<&str>| source_pcm(&s, &program, &inputs, pv, gain, 1920, 2);
        assert!(pcm(AudioSource::Program, None)
            .iter()
            .all(|v| (*v - 0.5).abs() < 1e-7));
        assert!(pcm(AudioSource::Source("a".into()), None)
            .iter()
            .all(|v| (*v - 0.125).abs() < 1e-7));
        assert!(pcm(AudioSource::Source("solid".into()), None)
            .iter()
            .all(|v| v.abs() < 1e-9));
        assert!(pcm(AudioSource::Preview, Some("a"))
            .iter()
            .all(|v| (*v - 0.125).abs() < 1e-7));
        assert!(pcm(AudioSource::Preview, None)
            .iter()
            .all(|v| v.abs() < 1e-9));
        assert_eq!(pcm(AudioSource::Program, None).len(), 3840);
    }

    /// #1070 review F1: a mix-minus return output's Program is its return
    /// PCM, and an excluded strip is silence on every route that names it:
    /// directly, through a `media_player` alias, as the preview selection,
    /// or as a discrete track. Another source still sounds.
    #[test]
    fn a_return_output_silences_its_excluded_strip_on_every_route() {
        let ret = block(0.1, 1920);
        let a = block(0.25, 1920);
        let b = block(0.5, 1920);
        let inputs = [("player", &a), ("b", &b)];
        let aliases: HashMap<String, String> = [("alias".to_owned(), "player".to_owned())].into();
        let excluded = ["player".to_owned()];
        let gain: &(dyn Fn(&str) -> f32 + Send + Sync) = &|_| 1.0;
        let pcm = |s: AudioSource, pv: Option<&str>| {
            let mut out = Vec::new();
            source_pcm_into(
                &mut out,
                &s,
                ret.interleaved(),
                &excluded,
                &inputs,
                &aliases,
                pv,
                gain,
                1920,
                2,
            );
            out
        };
        let all =
            |v: Vec<f32>, want: f32| v.len() == 3840 && v.iter().all(|x| (x - want).abs() < 1e-7);
        assert!(
            all(pcm(AudioSource::Program, None), 0.1),
            "program is the return"
        );
        for silenced in [
            AudioSource::Source("player".into()),
            AudioSource::Source("alias".into()),
            AudioSource::Preview,
            AudioSource::Track {
                name: "t".into(),
                input: "alias".into(),
            },
        ] {
            assert!(
                all(pcm(silenced.clone(), Some("alias")), 0.0),
                "{silenced:?}"
            );
        }
        assert!(all(pcm(AudioSource::Source("b".into()), None), 0.5));
        assert!(all(pcm(AudioSource::Preview, Some("b")), 0.5));
    }

    /// PR 2 (#306, §5.1): `follow` on a routed layout carries the layout's
    /// `audio` attribute; an explicit choice is unaffected by it.
    #[test]
    fn follow_on_a_layout_resolves_its_audio_attribute() {
        use multiview_config::LayoutAudio;
        let bus = |audio: multiview_config::LayoutAudio| {
            PictureBus::Layout(crate::routing_aux::LayoutRef::new(Arc::new(
                crate::aux_layout::RoutedLayout {
                    cell_indices: std::collections::HashMap::new(),
                    feedback: None,
                    sampling: multiview_config::layout_doc::RoutedSampling::Reference,
                    id: "L".to_owned(),
                    layout: multiview_core::layout::Layout {
                        name: "L".to_owned(),
                        canvas: multiview_core::layout::Canvas {
                            width: 16,
                            height: 16,
                            fps_num: 25,
                            fps_den: 1,
                        },
                        cells: Vec::new(),
                    },
                    slates: Vec::new(),
                    audio,
                    overlays: multiview_config::LayoutOverlays::none(),
                    revision: 0,
                },
            )))
        };
        assert_eq!(
            AudioChoice::Follow.resolve(&bus(LayoutAudio::Program)),
            AudioSource::Program
        );
        assert_eq!(
            AudioChoice::Follow.resolve(&bus(LayoutAudio::None)),
            AudioSource::Silence
        );
        assert_eq!(
            AudioChoice::Follow.resolve(&bus(LayoutAudio::Source("cam".into()))),
            AudioSource::Source("cam".into())
        );
        assert_eq!(
            AudioChoice::Program.resolve(&bus(LayoutAudio::None)),
            AudioSource::Program
        );
    }
}
