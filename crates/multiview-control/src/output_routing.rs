//! The control-plane seam for **output feed routing** (ADR-0108 slice 1,
//! design `docs/architecture/output-routing.md` §6.2-§6.4).
//!
//! The engine side lives in `multiview-cli` (the bake consumer's router); this
//! crate never depends on it. [`OutputRouting`] is the narrow trait the binary
//! implements over its handle. Outputs are addressed here by their **config
//! id** ([`multiview_config::Output::id`]); the HTTP layer maps the API id the
//! caller addressed onto it from the accepted output resources.
//!
//! Isolation (invariant #10): every call on the trait is non-blocking
//! (`try_take` is a bounded `try_send`, `snapshot` a wait-free load). The
//! outcome relay runs on its own thread + task and never touches the clock.
//! All state here is bounded: the take store (one record per take
//! `Idempotency-Key`, capped in total and per principal; settled records are
//! evicted oldest-first under pressure, pending ones never) and both rate
//! limiters have fixed caps.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use multiview_config::{AudioFeed, VideoFeed};

/// One resolved pre-placement input. Unlike the public address, execution
/// and cast identity must distinguish both sides of an overlapping rebind.
/// This type is internal: never deserialize the owner from a request.
#[derive(Debug, Clone)]
pub struct CellBinding {
    /// Before-read fence, not part of the reusable picture or cast identity.
    pub revision: u64,
    /// Stable instance and cell.
    pub address: Arc<multiview_config::CellFeed>,
    /// Authorized input resolved from that instance's immutable body.
    pub input: String,
}

impl PartialEq for CellBinding {
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address && self.input == other.input
    }
}

impl Eq for CellBinding {}

impl std::hash::Hash for CellBinding {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (&self.address, &self.input).hash(state);
    }
}

impl CellBinding {
    /// Owner-specific key for internal work and cast content, not discovery.
    #[must_use]
    pub fn content_name(&self) -> String {
        format!(
            "bound:{}:{}{}",
            self.input.len(),
            self.input,
            self.address.picture_bus()
        )
    }
}

/// The picture bus a take routes onto an output (every [`VideoFeed`]: slice 3
/// added stored layouts).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RoutedFeed {
    /// The Program bus (follows the switcher; the startup encoder).
    Program,
    /// The M/E's Preview bus.
    Preview,
    /// The Program picture before the overlay bake (no labels, no tally).
    Clean,
    /// One source directly (camera, media player, generator).
    Source(String),
    /// A stored layout (ADR-0108 slice 3): an aux canvas of its cells.
    Layout(String),
    /// A resolved layout input. A logical bus label alone cannot authorize it.
    Cell(CellBinding),
}

impl RoutedFeed {
    /// The routed feed of `feed` (`None` for a feed kind this build does not
    /// know).
    #[must_use]
    pub fn of(feed: &VideoFeed) -> Option<Self> {
        use multiview_config::OutputBus;
        match feed {
            VideoFeed::Bus(OutputBus::Program) => Some(Self::Program),
            VideoFeed::Bus(OutputBus::Preview) => Some(Self::Preview),
            VideoFeed::Bus(OutputBus::Clean) => Some(Self::Clean),
            VideoFeed::Source(id) => Some(Self::Source(id.clone())),
            VideoFeed::Layout(id) => Some(Self::Layout(id.clone())),
            _ => None,
        }
    }

    /// The picture-bus name (`program`, `preview`, `clean`, `src:<id>`,
    /// `aux:<layout>`).
    #[must_use]
    pub fn bus_name(&self) -> String {
        match self {
            Self::Program => "program".to_owned(),
            Self::Preview => "preview".to_owned(),
            Self::Clean => "clean".to_owned(),
            Self::Source(id) => format!("src:{id}"),
            Self::Layout(id) => format!("aux:{id}"),
            Self::Cell(binding) => binding.address.picture_bus(),
        }
    }

    /// Parse a picture-bus name back (`None` for an unknown name).
    #[must_use]
    pub fn from_bus_name(name: &str) -> Option<Self> {
        match name {
            "program" => Some(Self::Program),
            "preview" => Some(Self::Preview),
            "clean" => Some(Self::Clean),
            _ => name
                .strip_prefix("src:")
                .map(|id| Self::Source(id.to_owned()))
                .or_else(|| {
                    name.strip_prefix("aux:")
                        .map(|id| Self::Layout(id.to_owned()))
                }),
        }
    }

    /// The config [`VideoFeed`] this routed feed persists as.
    #[must_use]
    pub fn video_feed(&self) -> VideoFeed {
        match self {
            Self::Program => VideoFeed::PROGRAM,
            Self::Preview => VideoFeed::Bus(multiview_config::OutputBus::Preview),
            Self::Clean => VideoFeed::Bus(multiview_config::OutputBus::Clean),
            Self::Source(id) => VideoFeed::Source(id.clone()),
            Self::Layout(id) => VideoFeed::Layout(id.clone()),
            Self::Cell(binding) => VideoFeed::Cell((*binding.address).clone()),
        }
    }
}

/// A stored layout resolved for routing (ADR-0108 slice 3): solved on the
/// control plane at take time against the running canvas, so the engine only
/// composes it (no I/O, no solving off the control plane).
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedLayout {
    /// Sampling used by the routed integer compositor.
    pub sampling: multiview_config::layout_doc::RoutedSampling,
    /// The stored layout id (the bus is `aux:<id>`).
    pub id: String,
    /// The solved layout (its canvas is the running canvas).
    pub layout: multiview_core::layout::Layout,
    /// Named cells only, indexed against this exact solved revision off clock.
    pub cell_indices: std::collections::HashMap<String, usize>,
    /// Clean delayed self-edges admitted only for routed output layouts.
    pub feedback: Option<std::sync::Arc<multiview_config::layout_doc::FeedbackPlan>>,
    /// Per cell, in `layout.cells` order: the slate a down cell shows.
    pub slates: Vec<multiview_config::FailoverSlate>,
    /// The layout's `audio` attribute: what an output carries when it routes
    /// this layout and its audio follows (§5.1).
    pub audio: multiview_config::LayoutAudio,
    /// The layout's `overlays` attribute: which multiview overlay layers the
    /// engine bakes onto this layout's aux canvas.
    pub overlays: multiview_config::LayoutOverlays,
    /// Resolution order ([`next_layout_revision`]): a body resolved later
    /// (after a later committed edit) has a higher revision, so the engine
    /// never lets an older body replace a newer one.
    pub revision: u64,
}

/// The next layout resolution revision (process-wide, monotonic). A take
/// takes it BEFORE it reads the layouts library; an edit or a delete takes it
/// AFTER its commit. So a take that read a body older than an edit always
/// has a lower revision than that edit (a take racing a commit may be
/// refused needlessly, never admitted wrongly).
#[must_use]
pub fn next_layout_revision() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::AcqRel)
}

impl RoutedLayout {
    /// Resolve a local, bound pre-placement input without walking the wall on
    /// the clock. Never substitute another instance, a virtual bus or Program.
    #[must_use]
    pub fn cell_binding(&self, address: &Arc<multiview_config::CellFeed>) -> Option<CellBinding> {
        if address.layout != self.id || address.cell.is_empty() || self.revision == 0 {
            return None;
        }
        let index = *self.cell_indices.get(&address.cell)?;
        let input = self.layout.cells.get(index)?.source.as_ref()?;
        if input.is_empty() || input.starts_with("layout:") || input.starts_with("bus:") {
            return None;
        }
        Some(CellBinding {
            address: Arc::clone(address),
            input: input.clone(),
            revision: self.revision,
        })
    }

    /// Whether every cell can be drawn by the integer aux path (§7): opacity
    /// exactly 1. A translucent cell needs a linear-light blend, which only
    /// Program's compositor does.
    #[must_use]
    pub fn integer_drawable(&self) -> bool {
        self.layout.cells.iter().all(|c| c.opacity >= 1.0)
    }
}

/// A resolved layout body shared between the control plane and the engine.
/// Equality is identity (two resolutions are two bodies).
#[derive(Debug, Clone)]
pub struct LayoutBody(pub Arc<RoutedLayout>);

impl PartialEq for LayoutBody {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for LayoutBody {}

/// The audio a take routes onto an output (ADR-0108 slice 2, §5.1). A
/// track is already resolved to its `audio-routing` route's input id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RoutedAudio {
    /// The audio of the output's video feed.
    Follow,
    /// The program mix.
    Program,
    /// Silence.
    None,
    /// One source's own audio.
    Source(String),
    /// One discrete `audio-routing` track (`[audio].routes[].target_track`)
    /// and the route's `input_id` it carries.
    Track {
        /// The track name.
        name: String,
        /// The route's input id.
        input: String,
    },
}

impl RoutedAudio {
    /// The engine label of the choice: `follow`, `program`, `none`,
    /// `src:<id>`, `track:<name>`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Follow => "follow".to_owned(),
            Self::Program => "program".to_owned(),
            Self::None => "none".to_owned(),
            Self::Source(id) => format!("src:{id}"),
            Self::Track { name, .. } => format!("track:{name}"),
        }
    }

    /// The config [`AudioFeed`] this choice persists as.
    #[must_use]
    pub fn audio_feed(&self) -> AudioFeed {
        match self {
            Self::Follow => AudioFeed::Follow,
            Self::Program => AudioFeed::Program,
            Self::None => AudioFeed::None,
            Self::Source(id) => AudioFeed::Source(id.clone()),
            Self::Track { name, .. } => AudioFeed::Tracks(vec![name.clone()]),
        }
    }
}

/// One take, already authorized by the HTTP layer. At least one of `video`
/// and `audio` is set; `video: None` is an audio-only take (the video is
/// untouched), `audio: None` keeps the output's audio choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputTakeRequest {
    /// The operation id minted for the take (echoed in its outcome).
    pub operation_id: String,
    /// The output's config id.
    pub output: String,
    /// The destination video feed (`None`: audio-only).
    pub video: Option<RoutedFeed>,
    /// The output's new audio choice (`None`: keep the current one).
    pub audio: Option<RoutedAudio>,
    /// The resolved layout body, for a [`RoutedFeed::Layout`] video feed.
    pub layout: Option<LayoutBody>,
    /// The authenticated key id the take is charged to (never client input).
    pub principal: String,
}

/// An atomic multi-crosspoint set of output takes (ADR-0110 decision 8,
/// output-routing.md §12.8, #308), already authorized and validated by the
/// HTTP layer. Every member lands at one adoption tick or none does; each
/// member reports one [`OutputOutcome`] carrying the set's `operation_id`.
#[derive(Debug, Clone)]
pub struct OutputTakeSet {
    /// The set's operation id (echoed in every member's outcome).
    pub operation_id: String,
    /// The authenticated key id the set is charged to (never client input).
    pub principal: String,
    /// One take per distinct output, each with a video feed. The members'
    /// own `operation_id`/`principal` are ignored (the set's apply).
    pub members: Vec<OutputTakeRequest>,
    /// The mixer half's handshake, shared with the `SwitcherVerb::PatchArmed`
    /// the caller sends to the switcher (`None`: no mixer member).
    pub arm: Option<Arc<multiview_engine::patch_set::SetArm>>,
}

/// Encoder sessions charged to one principal (attribution only, ADR-0122).
/// There is no per-caller cap. A new encode is admitted from GPU capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrincipalSessions {
    /// Live-opened keys, opens in flight and set reservations charged to it.
    pub held: usize,
    /// No per-caller cap. Always `None` (ADR-0122). Kept so a reader cannot
    /// mistake a missing field for the old constant 2.
    pub max: Option<usize>,
}

/// Why a take could not be enqueued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeSubmitError {
    /// The engine take mailbox is full or the run ended (503 `engine-busy`).
    Busy,
    /// The engine does not route this output (no run index, or a kind
    /// slice 1 cannot cut cleanly).
    Unroutable,
}

/// A refusal a plan can predict before the take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanRefusal {
    /// The output's kind cannot be routed in this release.
    OutputKindUnroutable,
    /// Preview or Clean requested on a run without an M/E.
    SwitcherRequired,
    /// A layout that is not composed yet would exceed
    /// `routing.max_aux_canvases` (§7 admission rule 1).
    AuxCapacity {
        /// Layout canvases composing now.
        active: usize,
        /// The limit.
        max: usize,
    },
    /// The output has no program-audio slot for a routed audio feed (NDI,
    /// AES67, display, or a run without program audio).
    AudioUnsupported,
    /// Clean while a downstream keyer is defined (ADR-0113, slice K2a):
    /// Program carries DSK pixels and pre-DSK Clean is not built yet.
    CleanUnavailableWithDsk,
}

/// The predicted audio cost of a take (§5.2, §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioPlanCost {
    /// `true` when the take changes the output's effective audio and the
    /// output has no private audio bus yet: +1 transient CPU AAC encode.
    pub needs_encoder: bool,
}

/// Operator sentence when the GPU encoder has no free session (ADR-0122).
/// No fleet count. A scoped principal may see it.
pub const GPU_ENCODER_FULL: &str =
    "This output needs its own encoder and the GPU has no free encoder.";

/// The predicted cost of a take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanCost {
    /// `true` when the take needs a new encoder (+1), `false` for +0.
    pub needs_encoder: bool,
    /// Live-opened encoder sessions in use (including opens in flight).
    /// Readback only. Not the admit decision (ADR-0122).
    pub sessions_in_use: usize,
    /// The sampled GPU encoder ceiling, when the driver reported one.
    /// `None` is not a cap and is not 6.
    pub sessions_max: Option<usize>,
    /// `true` when the latest GPU sample shows every reporting GPU at its
    /// encoder ceiling. `false` when there is no sample, no ceiling, or a
    /// GPU with room.
    ///
    /// Current drivers report no session ceiling, so this stays `false` and
    /// the plan admits. The open is the refusal: the driver answers a full
    /// encoder, and that answer is `refused:capacity` (ADR-0122).
    pub encoder_full: bool,
    /// `true` when the take starts a new layout canvas (+1 aux canvas).
    pub needs_aux_canvas: bool,
}

impl PlanCost {
    /// Whether the take fits. A shared encode (+0) always fits. A new encode
    /// fits unless the GPU sample says the encoder is full.
    #[must_use]
    pub fn fits(&self) -> bool {
        !self.needs_encoder || !self.encoder_full
    }
}

/// The cheapest path a crosspoint onto an output's video slot takes
/// (ADR-0110, output-routing §12.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanPath {
    /// Passthrough (§12.5, #344 D2b): the source's compressed video goes to
    /// the output unchanged: 0 decode, 0 encode, 0 session.
    P0,
    /// An encoded bus with key (picture, format, settings) is already live:
    /// +0 encoders.
    P1,
    /// The picture is identity at the output's format: + 1 encode.
    P2,
    /// Anything else: + 1 convert per distinct (picture, format), + 1 encode.
    P3,
}

impl PlanPath {
    /// The wire name (`P0`, `P1`, `P2`, `P3`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::P0 => "P0",
            Self::P1 => "P1",
            Self::P2 => "P2",
            Self::P3 => "P3",
        }
    }
}

/// The plan of one crosspoint onto an output's video slot 0 (#342 B2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotPlan {
    /// The path (§12.4).
    pub path: PlanPath,
    /// The encoder cost, sessions and fit (as [`OutputRouting::plan`]).
    pub cost: PlanCost,
    /// `1` when a P3 needs a convert whose (picture, format) feed is not
    /// live yet, else `0`.
    pub converts: u8,
    /// Why the crosspoint is not P0 (#344 D2b): the first passthrough miss
    /// (`passthrough-not-supported-on-medium`, a §12.5 match-rule miss), or
    /// `None` (P0, or a feed that is not a source). Never names a source.
    pub passthrough: Option<String>,
}

/// One output's passthrough readback (#344 D2b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassthroughLive {
    /// `opening`, `metering`, `moving`, `passthrough`, `slate`, `bridging`,
    /// `returning`, `unavailable`.
    pub state: String,
    /// Why it is not passing through (never names a source).
    pub reason: Option<String>,
}

/// The video bit rate of an output whose video slot 0 names none, kbit/s:
/// the run's base encode default. The control plane compares a PUT's
/// EFFECTIVE bitrate against it (review M-4); the engine encodes at it.
pub const DEFAULT_VIDEO_KBPS: u32 = 4_000;

/// A live format reset of one output (#342 B3), already authorized and
/// rate-limited by the HTTP layer and submitted BEFORE the store commit
/// (review X2).
#[derive(Debug, Clone, PartialEq)]
pub struct OutputReformatRequest {
    /// The operation id minted for the reset (echoed in its outcome).
    pub operation_id: String,
    /// The output's config id.
    pub output: String,
    /// The output's NEW accepted config (its `format` and video slot 0
    /// bitrate are what changed).
    pub config: multiview_config::Output,
    /// The authenticated key id the encoder is charged to.
    pub principal: String,
}

/// Why a live format reset could not be started: the caller keeps the
/// restart-pending answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReformatSubmitError {
    /// The change needs a restart (the kind carries parameter sets out of
    /// band, the codec changed, no running engine, …).
    RestartRequired,
    /// The engine mailbox is full or the run ended.
    Busy,
}

/// Diagnostic sample of a shared auxiliary picture feed, before any encoder
/// worker conversion. Counts are approximate slot-lifetime totals, not per
/// consumer charges. Neither frames sent nor encoded packets are inferred.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PictureWork {
    /// Most recent published output tick.
    pub tick: u64,
    /// Feed width, not necessarily the encoded width.
    pub width: u32,
    /// Feed height.
    pub height: u32,
    /// Frames published, including shared frames.
    pub published: u64,
    /// Source or preview fits actually performed.
    pub fitted: u64,
    /// Whole-picture cache hits, excluding individual cell hits.
    pub reused: u64,
    /// Layout cells using an existing fitted surface.
    pub shared_cells: u64,
    /// Layout cell box-filter operations actually performed.
    pub box_blits: u64,
    /// Layout compositions forwarding a whole surface before overlays.
    pub forwarded: u64,
    /// Successful layout overlay bakes.
    pub baked: u64,
    /// Only when this feed's current clean writer owns a frame store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history: Option<FrameStoreWork>,
}

/// Measured payload and activity of one shared clean writer since its last
/// reset, before overlays. A tick may have many reads but at most one copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FrameStoreWork {
    /// Allocated NV12 payload including the writer spare.
    pub reserved_bytes: u64,
    /// Actual bytes copied into the detached pool.
    pub copied_bytes: u64,
    /// Unchanged publications committed without copying.
    pub reused: u64,
    /// Per-cell reads without a picture, including startup and skipped ticks.
    pub missing_reads: u64,
    /// Commits lost because all writer buffers were in use.
    pub exhausted: u64,
    /// Commits rejected because the source format differed.
    pub incompatible: u64,
}

/// Last successful NV12 input to a rendition, after fit and gap fill. Totals
/// belong to the worker, not the output or the current selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FormattedVideo {
    /// Output clock index submitted to the encoder.
    pub tick: u64,
    /// Surface width in pixels.
    pub width: u32,
    /// Surface height in pixels.
    pub height: u32,
    /// Successful submissions, including holds and encoder delay.
    pub submitted: u64,
}

/// Actual video offered at the physical output's complete-window boundary.
/// Run totals span route changes, not a sink acknowledgement or additive cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EncodedVideoWork {
    /// Windows with at least one non-empty video payload.
    pub windows: u64,
    /// Non-empty video packets.
    pub packets: u64,
    /// Encoded video payload bytes, excluding container overhead.
    pub bytes: u64,
    /// Video packets marked as keyframes.
    pub keyframes: u64,
}

/// Exact execution bindings captured atomically with the public bus names.
/// During replacement those names can be equal and the two owners different.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CellOwners {
    /// Actual layout on the picture output, not the latest library edit.
    pub layout: Option<LayoutBody>,
    /// Frozen layout target, including an audio-only stay on the same wall.
    pub pending_layout: Option<LayoutBody>,
    /// Currently on air.
    pub current: Option<CellBinding>,
    /// Frozen target, including a pending audio-only stay.
    pub pending: Option<CellBinding>,
}

impl RoutedFeed {
    /// A logical cell name alone is never enough to identify live content.
    #[must_use]
    pub fn from_snapshot(bus: &str, owner: Option<&CellBinding>) -> Option<Self> {
        match owner {
            Some(cell) => {
                (cell.revision != 0 && !cell.input.is_empty() && cell.address.picture_bus() == bus)
                    .then(|| Self::Cell(cell.clone()))
            }
            None => Self::from_bus_name(bus),
        }
    }
}

/// One output's live routing readback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLive {
    /// Internal ownership proof, not a client-supplied binding.
    pub cells: CellOwners,
    /// The current picture bus name.
    pub bus: String,
    /// The tick its current feed started.
    pub since_tick: u64,
    /// A take in progress: destination bus name and ticks held.
    pub pending: Option<(String, u64)>,
    /// The current bus is holding its last picture beyond the degraded bound.
    pub degraded: bool,
    /// The audio the output carries (engine label: `program`, `none`,
    /// `src:<id>`, `track:<name>`, `preview`); `None` when the run carries
    /// no program audio.
    pub audio: Option<String>,
    /// The audio choice label of the pending take, when it carries one.
    pub pending_audio: Option<String>,
    /// Whether the output runs a private encoded audio bus now.
    pub private_audio: bool,
    /// Sources still heard besides `audio` while an audio crossfade lands
    /// (engine labels): `audio` already names the destination.
    pub audio_outgoing: Vec<String>,
    /// Why a mix-minus return output carries silence instead of what
    /// `audio` names: `excluded:<id>` (the routed source is one the return
    /// leaves out) or `no_return` (its return bus is missing); `None`
    /// otherwise (#1070 follow-up).
    pub audio_silenced: Option<String>,
}

impl OutputLive {
    /// The exact landed feed, never resolved from a newer desired document.
    #[must_use]
    pub fn current_feed(&self) -> Option<RoutedFeed> {
        RoutedFeed::from_snapshot(&self.bus, self.cells.current.as_ref())
    }

    /// Pending intent from the same observation.
    #[must_use]
    pub fn pending_feed(&self) -> Option<RoutedFeed> {
        RoutedFeed::from_snapshot(&self.pending.as_ref()?.0, self.cells.pending.as_ref())
    }
}

/// The engine's routing readback.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingLive {
    /// Per output config id.
    pub outputs: HashMap<String, OutputLive>,
    /// Video encoders running (base + live-opened).
    pub encoders: usize,
    /// Live-opened encoder sessions in use. Readback only (ADR-0122).
    pub sessions_in_use: usize,
    /// The sampled GPU encoder ceiling, when one is known. Absent when the
    /// driver reports none. Not an admit cap.
    pub sessions_max: Option<usize>,
    /// Clock ticks the routed-picture thread could not take.
    pub dropped_ticks: u64,
    /// Passthrough (P0) totals (#344 D2b).
    pub passthrough: PassthroughTotals,
}

/// Passthrough (P0) counters of the run (#344 D2b): keys open (no encoder
/// session each) and cumulative AU / repeat / drift-drop / stall / slate /
/// bridge counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PassthroughTotals {
    /// Passthrough keys open.
    pub keys: usize,
    /// Source access units passed through.
    pub aus: u64,
    /// Repeat (skip) access units emitted by drift corrections.
    pub repeats: u64,
    /// Access units dropped by drift corrections.
    pub drift_drops: u64,
    /// Runs ended by a stall.
    pub stalls: u64,
    /// Ticks emitted from a format slate.
    pub slate_ticks: u64,
    /// Moves onto an on-demand picture bridge.
    pub bridges: u64,
    /// Bridges that found no encoder session (stayed on the slate).
    pub bridges_refused: u64,
}

/// One terminal take outcome from the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputOutcome {
    /// The take's operation id (empty for an unrequested fallback).
    pub operation_id: String,
    /// The output's config id.
    pub output: String,
    /// The tick the outcome was decided.
    pub tick: u64,
    /// `applied` | `superseded` | `refused:*` | `fallback:*`.
    pub outcome: String,
    /// The output's feed after this outcome, when the engine knows it
    /// (always set for `applied`: the feed to persist). Carried here so
    /// persistence never depends on control-plane bookkeeping.
    pub feed: Option<RoutedFeed>,
    /// The output's audio choice after this outcome, when the engine knows
    /// it (`None` for a run without program audio).
    pub audio: Option<RoutedAudio>,
}

/// A live subtitle re-patch of one output (slice F #345 part F2), already
/// authorized, validated and rate-limited by the HTTP layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTakeRequest {
    /// The operation id minted for the take (echoed in its outcome).
    pub operation_id: String,
    /// The output's config id.
    pub output: String,
    /// Slot index → its new source (`None` = unpatched), each slot once.
    pub slots: Vec<(usize, Option<String>)>,
    /// The authenticated key id the take is attributed to.
    pub principal: String,
}

/// Why the engine did not apply a subtitle re-patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleTakeError {
    /// No running engine run (between runs, or the run ended): 503
    /// `engine-busy`, the key freed.
    Busy,
    /// The run does not sample this output's subtitle slots (the output is
    /// not in this run, or the slot was declared after the run started:
    /// restart-pending). Reported as `subtitle:refused:not-in-run`.
    NotInRun,
}

/// A temporary, video-only return from a direct source's encoder input.
/// Output IDs are config IDs, never engine indices or API aliases.
#[derive(Clone, Debug)]
pub struct ReturnRequest {
    /// Output supplying the pre-encode picture.
    pub upstream: String,
    /// Required landed direct source.
    pub source: String,
    /// Exclusive wall output.
    pub destination: String,
    /// Required landed layout instance.
    pub layout: String,
    /// Empty named cell in the instance.
    pub cell: String,
    /// Positive delay in program ticks.
    pub delay: u16,
    /// Maximum lifetime from the sampled encoder submission, in ticks.
    pub duration: u32,
}

/// Snapshot-bound offer. Inspect and authorize the actual layout closure
/// before enqueueing. Dropping an offer does not reserve any history.
pub trait ReturnOffer: Send {
    /// Process-local run, upstream and destination landing ticks, and wall
    /// slot generation. Stable as samples advance; never expose raw in HTTP.
    fn landing(&self) -> [u64; 4];
    /// Whether this engine explicitly enables HTTP submission, not just planning.
    fn submission_enabled(&self) -> bool {
        false
    }
    /// Frozen wall body, not its successor in the library.
    fn wall(&self) -> &LayoutBody;
    /// Observed worker input, including dimensions and tick.
    fn sample(&self) -> FormattedVideo;
    /// Full detached payload ceiling, before writer sharing.
    fn bytes(&self) -> usize;
    /// First excluded display tick.
    fn end(&self) -> u64;
    /// Off clock only. Transfers control of the lease to the caller.
    fn enqueue(self: Box<Self>, epoch: crate::auth::KeyEpoch) -> Option<Box<dyn ReturnControl>>;
}

/// Held by the authorization controller. Drop to revoke.
pub trait ReturnControl: Send + Sync {
    /// Fence pending acceptance and report the final boundary tick. The
    /// default is only for implementations with immutable acceptance.
    fn close_before_release(&self) -> Option<u64> {
        self.applied_tick()
    }
    /// Boundary acceptance, not delivery confirmation.
    fn applied_tick(&self) -> Option<u64>;
    /// Rejected, retired, or no longer on the same run.
    fn finished(&self) -> bool;
}

/// The engine seam the binary implements (all calls non-blocking).
pub trait OutputRouting: Send + Sync {
    /// Prepare a temporary return without allocating frames. Unsupported
    /// engines refuse, rather than falling back to an unformatted source.
    fn plan_return(&self, _request: ReturnRequest) -> Option<Box<dyn ReturnOffer>> {
        None
    }

    /// Predict a take's cost and refusals.
    ///
    /// # Errors
    /// The refusal the take would certainly meet.
    fn plan(&self, output: &str, feed: &RoutedFeed) -> Result<PlanCost, PlanRefusal>;
    /// Predict a take's audio cost: `video` is the take's new video feed
    /// (`None`: unchanged), `audio` its audio choice (`None`: unchanged).
    ///
    /// # Errors
    /// [`PlanRefusal::AudioUnsupported`] when `audio` is an explicit choice
    /// the output cannot carry; [`PlanRefusal::OutputKindUnroutable`] for an
    /// output the engine does not route.
    fn plan_audio(
        &self,
        output: &str,
        video: Option<&RoutedFeed>,
        audio: Option<&RoutedAudio>,
    ) -> Result<AudioPlanCost, PlanRefusal>;
    /// [`Self::plan_audio`] for a take onto a routed layout whose `audio`
    /// attribute is `layout_audio` (what `follow` resolves to on it, §5.1).
    /// The default ignores the attribute (the program mix).
    ///
    /// # Errors
    /// As [`Self::plan_audio`].
    fn plan_layout_audio(
        &self,
        output: &str,
        video: &RoutedFeed,
        layout_audio: &multiview_config::LayoutAudio,
        audio: Option<&RoutedAudio>,
    ) -> Result<AudioPlanCost, PlanRefusal> {
        let _ = layout_audio;
        self.plan_audio(output, Some(video), audio)
    }
    /// Enqueue an authorized take without waiting.
    ///
    /// # Errors
    /// [`TakeSubmitError`] when it cannot be enqueued.
    fn try_take(&self, take: OutputTakeRequest) -> Result<(), TakeSubmitError>;
    /// Enqueue an authorized atomic set without waiting (#308). The default
    /// refuses: an engine without set support never half-applies one.
    ///
    /// # Errors
    /// [`TakeSubmitError`] when it cannot be enqueued.
    fn try_take_set(&self, set: OutputTakeSet) -> Result<(), TakeSubmitError> {
        let _ = set;
        Err(TakeSubmitError::Unroutable)
    }
    /// Encoder sessions charged to `principal` (attribution, ADR-0122).
    /// `max` is always `None`: there is no per-caller cap. `None` for the
    /// whole value when the run has no per-principal accounting.
    fn principal_sessions(&self, principal: &str) -> Option<PrincipalSessions> {
        let _ = principal;
        None
    }
    /// Whether `extra` new encodes fit the latest GPU sample (ADR-0122).
    /// The default admits: a GPU-free build and a missing sample are not
    /// proof the encoder is full. The open result stands. The output clock
    /// does not call this.
    fn encode_fits(&self, extra: usize) -> bool {
        let _ = extra;
        true
    }
    /// The complete identity of the encoder a take of `feed` onto `output`
    /// would open (#308 §12.8 rule 1): the engine's encoder-sharing key —
    /// the feed at the output's format, the output's encoder settings and
    /// its landed live reset's settings. Two set members with equal
    /// identities share one new encoder; different identities are two.
    /// `None` when unknown: the member counts as its own encoder, so the
    /// set's delta is never under-counted.
    fn encoder_identity(&self, output: &str, feed: &RoutedFeed) -> Option<String> {
        let _ = (output, feed);
        None
    }
    /// Check the peak overlap for distinct requested layout writers against
    /// current, pending and retiring writers. No reservation or identity leak.
    fn history_take_fits(&self, writers: &[(&str, usize)]) -> bool {
        writers.is_empty()
    }
    /// Preflight a positive frame-store requirement before persisting an edit.
    /// Adapters without per-writer accounting cannot admit a live store.
    /// This is not a reservation: clock admission remains authoritative.
    fn history_edit_fits(&self, id: &str, _bytes: usize) -> bool {
        !self.routed_layouts().iter().any(|active| active == id)
    }
    /// A stored layout changed in the accepted library (ADR-0108 §10.1):
    /// `Some(body)` is its newly resolved body (outputs on it follow it live,
    /// at an IDR); `None` means it was deleted or no longer routes (outputs
    /// on it fall back to Program). Never waits; `false` when the engine
    /// refused the change (with no run there is nothing to tell: `true`).
    fn layout_changed(&self, id: &str, body: Option<LayoutBody>) -> bool {
        let _ = (id, body);
        false
    }
    /// As `layout_changed`, with authorized output/address pairs for refreshing
    /// existing cell feeds. No other output may acquire an edited cell owner.
    fn layout_changed_with_cells(
        &self,
        id: &str,
        body: Option<LayoutBody>,
        _cells: Vec<(String, CellBinding)>,
    ) -> bool {
        self.layout_changed(id, body)
    }
    /// The layout ids on air or pending on any output, from the latest
    /// readback (empty with no run).
    fn routed_layouts(&self) -> Vec<String> {
        Vec::new()
    }
    /// The latest readback (`None` before a run published one).
    fn snapshot(&self) -> Option<RoutingLive>;
    /// Independent per-run physical egress totals by output configuration id.
    /// Missing means unobserved, not zero. Not tied to a particular route tick.
    fn encoded_video(&self) -> HashMap<String, EncodedVideoWork> {
        HashMap::new()
    }
    /// Sample shared auxiliary feeds by output config id from the same route
    /// revision. Missing data means unobserved, not zero work.
    fn snapshot_with_work(
        &self,
        _work: Option<&mut HashMap<String, PictureWork>>,
    ) -> Option<RoutingLive> {
        self.snapshot()
    }
    /// Capture settled audio labels and discrete owners from one publication.
    /// `transition` denotes a live slot without a confirmed upstream; never
    /// infer a missing owner or an ambiguous signal from the desired config.
    fn snapshot_for_fabric(
        &self,
        work: Option<&mut HashMap<String, PictureWork>>,
        _track_inputs: Option<&mut HashMap<String, String>>,
        _formatted: Option<&mut HashMap<String, FormattedVideo>>,
    ) -> Option<RoutingLive> {
        self.snapshot_with_work(work)
    }
    /// The outcome stream; `Some` exactly once.
    fn subscribe_outcomes(&self) -> Option<std::sync::mpsc::Receiver<OutputOutcome>>;
    /// Reset `output` live to its new format / video bitrate (#342 B3):
    /// non-blocking; the outcome rides `route.output` (`reset:applied` or
    /// `reset:refused:<reason>`). The default answers `RestartRequired`
    /// (an engine without a live reset path).
    ///
    /// # Errors
    /// [`ReformatSubmitError`] when it cannot be started live.
    fn try_reformat(&self, request: OutputReformatRequest) -> Result<(), ReformatSubmitError> {
        let _ = request;
        Err(ReformatSubmitError::RestartRequired)
    }

    /// The §12.4 path the output's video slot 0 is carried on now (#342 B2:
    /// Program at the output's format is its base key, P1; a routed picture
    /// identity at the output's format P2; else P3). `None` when unknown.
    fn current_path(&self, _output: &str) -> Option<PlanPath> {
        None
    }

    /// The output's passthrough state (#344 D2b; `None`: no candidate).
    fn current_passthrough(&self, _output: &str) -> Option<PassthroughLive> {
        None
    }

    /// Plan a crosspoint onto the output's video slot 0 with its §12.4 path
    /// (#342 B2). The default derives it from [`Self::plan`] alone: P1 when
    /// no encoder is needed, else P3 (an implementor that cannot tell an
    /// identity picture reports the conservative path).
    ///
    /// # Errors
    /// The refusal the take would certainly meet.
    fn plan_slot(&self, output: &str, feed: &RoutedFeed) -> Result<SlotPlan, PlanRefusal> {
        let cost = self.plan(output, feed)?;
        Ok(SlotPlan {
            path: if cost.needs_encoder {
                PlanPath::P3
            } else {
                PlanPath::P1
            },
            cost,
            converts: u8::from(cost.needs_encoder),
            passthrough: None,
        })
    }

    /// Re-patch subtitle slots of one output live (slice F #345 part F2):
    /// the engine replaces that output's route table (RCU, wait-free, never
    /// waits on the sampler). `Ok(tick)` means the table was swapped; `tick`
    /// is a completed-tick lower bound observed before the swap (`0`:
    /// possibly no tick completed yet), not a landing tick. A sample already
    /// in flight finishes on the old table; the first table read that starts
    /// after the swap sees the new route, unless a later take supersedes it
    /// first (then it is never sampled) or the run ends first. A run that
    /// ended, is tearing down or was replaced is never mutated: `Busy`. Called under the control plane's
    /// subtitle serialization; must not block. The default answers `Busy`
    /// (an engine without subtitle slots).
    ///
    /// # Errors
    /// [`SubtitleTakeError`] when it was not applied.
    fn try_take_subtitles(&self, take: SubtitleTakeRequest) -> Result<u64, SubtitleTakeError> {
        let _ = take;
        Err(SubtitleTakeError::Busy)
    }

    /// The live subtitle route table of `output` (slot → source) from the
    /// running engine, `None` when no run samples it.
    fn subtitle_routes(&self, output: &str) -> Option<Vec<Option<String>>> {
        let _ = output;
        None
    }
}

/// Shared handle to an installed [`OutputRouting`].
pub type SharedOutputRouting = Arc<dyn OutputRouting>;

/// Take records held by the take store (all principals together). At the cap
/// a new distinct key evicts the oldest **settled** record; only when every
/// record is still pending does it fail closed (`idempotency-capacity`). A
/// pending record is never evicted, so a key answered `accepted` always replays
/// its own operation while its outcome is unknown.
pub const MAX_TAKE_RECORDS: usize = crate::concurrency::MAX_IDEMPOTENCY_RESERVATIONS;
/// Take records one principal may hold. At this cap the principal's own oldest
/// settled record is evicted first; a principal whose records are all pending
/// gets `idempotency-capacity` while every other principal is unaffected.
pub const MAX_TAKE_RECORDS_PER_PRINCIPAL: usize = 256;
/// Takes per second per output (§6.4).
pub const TAKES_PER_OUTPUT_PER_SEC: usize = 2;
/// Takes per second per principal (§6.4).
pub const TAKES_PER_PRINCIPAL_PER_SEC: usize = 10;
/// Principals tracked by the limiter (least recently used evicted first).
pub const MAX_LIMITED_PRINCIPALS: usize = 1024;
/// Outputs tracked by the limiter (keys are existing outputs; a hard cap
/// still bounds the map if outputs churn).
pub const MAX_LIMITED_OUTPUTS: usize = 1024;
const RATE_WINDOW: Duration = Duration::from_secs(1);

/// Operation-id prefix of EVERY take the engine issues itself at run start to
/// re-apply persisted state (a start-up, or boot, take): `boot:<output
/// index>` for the video (or combined) take, [`BOOT_AUDIO_TAKE_PREFIX`] for an
/// audio-only one. The one shared definition: the engine mints these ids and
/// the outcome relay recognises them by [`is_boot_take`]. A boot outcome is
/// never persisted, applied or not: the accepted row is the operator's intent.
/// PR #352 round 2: the engine keys every boot id on the run's OUTPUT INDEX,
/// never on a parsed config id — a config id (an HLS one is a path) can be
/// arbitrarily long, so a config-id-derived id risked truncation collisions
/// or outright rejection by the take-id length check. The relay here only
/// ever matches the prefix, so it is unaffected either way.
pub const BOOT_TAKE_PREFIX: &str = "boot:";
/// Operation-id prefix of an audio-only boot take: `boot:audio:<output
/// index>` (itself under [`BOOT_TAKE_PREFIX`]).
pub const BOOT_AUDIO_TAKE_PREFIX: &str = "boot:audio:";

/// Whether `operation_id` names a start-up (boot) take the engine issued
/// itself — never a client take (those carry a minted [`crate::command::OperationId`]).
#[must_use]
pub fn is_boot_take(operation_id: &str) -> bool {
    operation_id.starts_with(BOOT_TAKE_PREFIX)
}

/// Operation-id prefix of a take the cast API issues on a cast output
/// (ADR-0111): `cast:<minted id>`. Such a take is never persisted: a cast
/// output shows what a cast stream asked for only while that stream lives,
/// and is back on Program when idle. An operator's take on the Routing page
/// carries a plain minted id and persists like any other.
pub const CAST_TAKE_PREFIX: &str = "cast:";

/// Whether `operation_id` names a take issued by the cast API.
#[must_use]
pub fn is_cast_take(operation_id: &str) -> bool {
    operation_id.starts_with(CAST_TAKE_PREFIX)
}

/// Whether an applied take with this operation id is written to the desired
/// config: every take except the engine's boot takes and the cast API's.
#[must_use]
pub fn persists_when_applied(operation_id: &str) -> bool {
    !is_boot_take(operation_id) && !is_cast_take(operation_id)
}

/// A recorded terminal outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedOutcome {
    /// The outcome string.
    pub outcome: String,
    /// The tick it was decided.
    pub tick: u64,
}

/// What an accepted take needs when its outcome arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTake {
    /// The output's API id (the event and the readback name this).
    pub api_id: String,
    /// The video feed to persist on `applied` (`None`: an audio-only take,
    /// which keeps the persisted video).
    pub feed: Option<RoutedFeed>,
    /// The audio choice the take carries, if any.
    pub audio: Option<RoutedAudio>,
    /// A subtitle re-patch (slice F #345 part F2): slot → source, sorted by
    /// slot, so the key binds the whole take; `None` for a video/audio take.
    pub subtitles: Option<Vec<(usize, Option<String>)>>,
}

/// A take's record for the life of its `Idempotency-Key` (or until it is
/// settled and evicted under pressure).
#[derive(Debug, Clone, PartialEq, Eq)]
struct TakeRecord {
    operation_id: crate::command::OperationId,
    take: PendingTake,
    outcome: Option<RecordedOutcome>,
    /// The principal the record is charged to.
    principal: String,
    /// Reservation order (the eviction age).
    seq: u64,
}

/// The result of [`OutputRoutingControl::reserve_take`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakeReservation {
    /// The key was unseen: enqueue the take under this new operation id.
    Fresh(crate::command::OperationId),
    /// The key already names THIS take (the stored take equals the one being
    /// reserved): answer it, never enqueue again.
    Replay(TakeReplay),
    /// The key already names a DIFFERENT take (another output, video or
    /// audio): refuse (409 `conflict`), never enqueue and never disclose the
    /// other take's operation (#342 review A1-r2). Decided under the same
    /// lock as the reservation, so two concurrent bodies cannot both miss it.
    Conflict,
    /// No record can be made: the principal's records (or, globally, every
    /// record) are all pending. Fail closed (`idempotency-capacity`).
    Capacity,
}

/// What a replayed key answers: its own operation and, once known, outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeReplay {
    /// The operation the key's first request enqueued.
    pub operation_id: crate::command::OperationId,
    /// Its terminal outcome, once the engine reported it.
    pub outcome: Option<RecordedOutcome>,
}

/// The take-scoped idempotency store: scoped key → record, plus operation id
/// → scoped key for settling. Bounded by `cap` records in total and
/// `per_principal` records per principal; under pressure the oldest SETTLED
/// record is evicted (the principal's own first), never a pending one.
#[derive(Debug)]
struct TakeStore {
    cap: usize,
    per_principal: usize,
    next_seq: u64,
    by_key: HashMap<String, TakeRecord>,
    by_op: HashMap<String, String>,
    /// Records held per principal (an entry is removed at zero, so this map is
    /// bounded by the record count).
    held: HashMap<String, usize>,
    /// Settled records by reservation order: the eviction queue.
    settled: std::collections::BTreeMap<u64, String>,
}

impl TakeStore {
    fn new(cap: usize, per_principal: usize) -> Self {
        Self::starting_at(cap, per_principal, 0)
    }

    /// A store whose next reservation gets `next_seq` (`new` starts at 0; a
    /// test starts near `u64::MAX` to prove the age never wraps).
    fn starting_at(cap: usize, per_principal: usize, next_seq: u64) -> Self {
        Self {
            cap,
            per_principal,
            next_seq,
            by_key: HashMap::new(),
            by_op: HashMap::new(),
            held: HashMap::new(),
            settled: std::collections::BTreeMap::new(),
        }
    }

    fn replay(&self, key: &str) -> Option<TakeReplay> {
        self.by_key.get(key).map(|r| TakeReplay {
            operation_id: r.operation_id.clone(),
            outcome: r.outcome.clone(),
        })
    }

    /// Remove `key`'s record and every index of it.
    fn remove(&mut self, key: &str) {
        let Some(record) = self.by_key.remove(key) else {
            return;
        };
        self.by_op.remove(record.operation_id.as_str());
        self.settled.remove(&record.seq);
        if let Some(count) = self.held.get_mut(&record.principal) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.held.remove(&record.principal);
            }
        }
    }

    /// Evict the oldest settled record (of `principal` only, when given).
    /// `false` when there is none: every candidate is pending.
    fn evict_oldest_settled(&mut self, principal: Option<&str>) -> bool {
        // O(records) at worst, on the control plane only, bounded by `cap`.
        let victim = self
            .settled
            .values()
            .find(|key| {
                principal.is_none_or(|p| self.by_key.get(*key).is_some_and(|r| r.principal == p))
            })
            .cloned();
        match victim {
            Some(key) => {
                self.remove(&key);
                true
            }
            None => false,
        }
    }

    fn reserve(&mut self, key: &str, principal: &str, take: PendingTake) -> TakeReservation {
        if let Some(record) = self.by_key.get(key) {
            // The key is bound to the take it was first reserved for: the
            // replay is answered only for that very take, atomically with the
            // reservation.
            if record.take != take {
                return TakeReservation::Conflict;
            }
            return TakeReservation::Replay(TakeReplay {
                operation_id: record.operation_id.clone(),
                outcome: record.outcome.clone(),
            });
        }
        // The reservation order is the eviction age: it must never wrap (a
        // wrapped seq would sort the NEWEST record first and evict it). A u64
        // cannot realistically run out; if it ever did, fail closed before
        // evicting anything.
        let (seq, Some(next_seq)) = (self.next_seq, self.next_seq.checked_add(1)) else {
            return TakeReservation::Capacity;
        };
        if self.held.get(principal).copied().unwrap_or(0) >= self.per_principal
            && !self.evict_oldest_settled(Some(principal))
        {
            return TakeReservation::Capacity;
        }
        if self.by_key.len() >= self.cap && !self.evict_oldest_settled(None) {
            return TakeReservation::Capacity;
        }
        let op = crate::command::OperationId::new();
        self.next_seq = next_seq;
        self.by_op.insert(op.as_str().to_owned(), key.to_owned());
        *self.held.entry(principal.to_owned()).or_insert(0) += 1;
        self.by_key.insert(
            key.to_owned(),
            TakeRecord {
                operation_id: op.clone(),
                take,
                outcome: None,
                principal: principal.to_owned(),
                seq,
            },
        );
        TakeReservation::Fresh(op)
    }

    fn release(&mut self, key: &str, op: &crate::command::OperationId) {
        if self.by_key.get(key).is_some_and(|r| r.operation_id == *op) {
            self.remove(key);
        }
    }

    /// Record `outcome` on `operation_id`'s take; the take it settles.
    fn settle(&mut self, operation_id: &str, outcome: RecordedOutcome) -> Option<PendingTake> {
        let key = self.by_op.get(operation_id)?.clone();
        let record = self.by_key.get_mut(&key)?;
        if record.outcome.is_none() {
            self.settled.insert(record.seq, key);
        }
        record.outcome = Some(outcome);
        Some(record.take.clone())
    }

    fn record(&self, operation_id: &str) -> Option<&TakeRecord> {
        let key = self.by_op.get(operation_id)?;
        self.by_key.get(key)
    }
}

/// A sliding one-second window limiter over a bounded key map.
#[derive(Debug)]
struct WindowLimiter {
    limit: usize,
    cap: usize,
    /// Key → (last use, events in the window).
    keys: HashMap<String, (Instant, VecDeque<Instant>)>,
}

impl WindowLimiter {
    fn new(limit: usize, cap: usize) -> Self {
        Self {
            limit,
            cap,
            keys: HashMap::new(),
        }
    }

    /// `Err(retry_after)` if `key` is over its limit at `now`.
    fn check(&mut self, key: &str, now: Instant) -> Result<(), Duration> {
        if let Some((_, events)) = self.keys.get_mut(key) {
            while events
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) >= RATE_WINDOW)
            {
                events.pop_front();
            }
            if events.len() >= self.limit {
                let oldest = events.front().copied().unwrap_or(now);
                return Err(RATE_WINDOW.saturating_sub(now.saturating_duration_since(oldest)));
            }
        }
        Ok(())
    }

    fn record(&mut self, key: &str, now: Instant) {
        if !self.keys.contains_key(key) && self.keys.len() >= self.cap {
            // Evict the least recently used key (O(n) over a bounded map,
            // control plane only).
            if let Some(lru) = self
                .keys
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| k.clone())
            {
                self.keys.remove(&lru);
            }
        }
        let entry = self
            .keys
            .entry(key.to_owned())
            .or_insert_with(|| (now, VecDeque::new()));
        entry.0 = now;
        entry.1.push_back(now);
        while entry.1.len() > self.limit {
            entry.1.pop_front();
        }
    }

    /// Undo the most recent [`Self::record`] of `key` at `at` (a request
    /// that was admitted but never reached the engine, review X2).
    fn refund(&mut self, key: &str, at: Instant) {
        if let Some((_, events)) = self.keys.get_mut(key) {
            if let Some(i) = events.iter().rposition(|t| *t == at) {
                events.remove(i);
            }
        }
    }

    fn len(&self) -> usize {
        self.keys.len()
    }
}

/// Per-output and per-principal take limits (§6.4), both bounded.
#[derive(Debug)]
pub struct TakeLimiter {
    inner: Mutex<(WindowLimiter, WindowLimiter)>,
}

impl Default for TakeLimiter {
    fn default() -> Self {
        Self::new(MAX_LIMITED_OUTPUTS, MAX_LIMITED_PRINCIPALS)
    }
}

impl TakeLimiter {
    /// A limiter tracking at most `outputs` outputs and `principals` principals.
    #[must_use]
    pub fn new(outputs: usize, principals: usize) -> Self {
        Self {
            inner: Mutex::new((
                WindowLimiter::new(TAKES_PER_OUTPUT_PER_SEC, outputs.max(1)),
                WindowLimiter::new(TAKES_PER_PRINCIPAL_PER_SEC, principals.max(1)),
            )),
        }
    }

    /// Admit one take of `principal` on `output` at `now`, or the
    /// `Retry-After` delay. Both limits are checked before either records.
    ///
    /// # Errors
    /// The delay until a slot frees.
    pub fn admit(&self, output: &str, principal: &str, now: Instant) -> Result<(), Duration> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let (outputs, principals) = &mut *guard;
        outputs.check(output, now)?;
        principals.check(principal, now)?;
        outputs.record(output, now);
        principals.record(principal, now);
        Ok(())
    }

    /// Give back a slot [`Self::admit`] charged at `at` for a request that
    /// never reached the engine (a busy mailbox or a restart-required
    /// reset, review X2): only a submitted take or reset is charged.
    pub fn refund(&self, output: &str, principal: &str, at: Instant) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let (outputs, principals) = &mut *guard;
        outputs.refund(output, at);
        principals.refund(principal, at);
    }

    /// Admit one request of `principal` touching every destination in
    /// `destinations` as ONE take against the principal's limit and one take
    /// per distinct destination (ADR-0110 §12.8 rule 3). All limits are
    /// checked before any records, so a refusal consumes nothing.
    ///
    /// # Errors
    /// The longest delay until every needed slot frees.
    pub fn admit_set(
        &self,
        destinations: &[String],
        principal: &str,
        now: Instant,
    ) -> Result<(), Duration> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let (outputs, principals) = &mut *guard;
        let mut wait: Option<Duration> = None;
        for destination in destinations {
            if let Err(delay) = outputs.check(destination, now) {
                wait = Some(wait.map_or(delay, |w| w.max(delay)));
            }
        }
        if let Err(delay) = principals.check(principal, now) {
            wait = Some(wait.map_or(delay, |w| w.max(delay)));
        }
        if let Some(wait) = wait {
            return Err(wait);
        }
        for destination in destinations {
            outputs.record(destination, now);
        }
        principals.record(principal, now);
        Ok(())
    }

    /// Refund every destination in `destinations` and the one principal
    /// charge made for them in one lock (undoes [`Self::admit_across`]'s
    /// per-limiter charge, #308 review A7): the counterpart to
    /// [`WindowLimiter::refund`] for a whole set's destinations on this one
    /// limiter.
    fn refund_many(&self, destinations: &[String], principal: &str, at: Instant) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let (outputs, principals) = &mut *guard;
        for destination in destinations {
            outputs.refund(destination, at);
        }
        principals.refund(principal, at);
    }

    /// Admit one multi-destination take as ONE atomic operation across
    /// every [`TakeLimiter`] it spans (#308 reviews A6/B3: a mixed set
    /// charges the mixer's `patch_limiter` for its mixer destinations and an
    /// output's `control.limiter` for its output destinations, the SAME
    /// limiter a single-output take's [`Self::admit`] uses). Locking two
    /// `check_set`-then-`record_set` calls separately (the slice-E2-round-1
    /// shape) left a window where a concurrent admission could pass both
    /// checks before either recorded, so two concurrent requests could both
    /// take the output's last slot. This method closes that window: it
    /// locks EVERY participating limiter's mutex at once, in one
    /// consistent order (by pointer address, so two concurrent admissions
    /// naming the same limiters never deadlock), checks every destination
    /// and that limiter's principal window, and only once every limiter has
    /// passed does it record on any of them — all still under the locks.
    /// The same limiter named twice (defensive) is deduped: its
    /// destinations are merged and its principal window charged once.
    /// Single-destination [`Self::admit`] keeps locking only its own
    /// mutex, so it stays mutually exclusive with a set admission that also
    /// touches that limiter.
    ///
    /// Only limiters with at least one destination in `parts` are charged
    /// (an empty slice names a limiter the set does not touch, so it is
    /// skipped, matching a single-limiter set charging only its own
    /// principal window).
    ///
    /// # Errors
    /// The longest delay until every needed slot frees; nothing is charged.
    pub fn admit_across<'a>(
        parts: &[(&'a TakeLimiter, &[String])],
        principal: &str,
        now: Instant,
    ) -> Result<SetCharge<'a>, Duration> {
        // Dedupe by limiter identity (pointer), merging each limiter's
        // distinct destinations; only a limiter the set actually touches
        // participates (and is charged).
        let mut grouped: Vec<(*const TakeLimiter, &'a TakeLimiter, Vec<String>)> = Vec::new();
        for (limiter, destinations) in parts {
            let ptr: *const TakeLimiter = *limiter;
            if let Some(entry) = grouped.iter_mut().find(|(p, _, _)| *p == ptr) {
                for destination in *destinations {
                    if !entry.2.contains(destination) {
                        entry.2.push(destination.clone());
                    }
                }
            } else {
                grouped.push((ptr, *limiter, destinations.to_vec()));
            }
        }
        grouped.retain(|(_, _, destinations)| !destinations.is_empty());
        // A consistent global lock order (by pointer address): two
        // concurrent set admissions spanning the same limiters always
        // acquire them in the same order, so neither can deadlock the
        // other.
        grouped.sort_by_key(|(ptr, _, _)| *ptr);
        let mut guards: Vec<std::sync::MutexGuard<'_, (WindowLimiter, WindowLimiter)>> =
            Vec::with_capacity(grouped.len());
        for (_, limiter, _) in &grouped {
            guards.push(limiter.inner.lock().unwrap_or_else(PoisonError::into_inner));
        }
        let mut wait: Option<Duration> = None;
        for ((_, _, destinations), guard) in grouped.iter().zip(guards.iter_mut()) {
            let (outputs, principals) = &mut **guard;
            for destination in destinations {
                if let Err(delay) = outputs.check(destination, now) {
                    wait = Some(wait.map_or(delay, |w| w.max(delay)));
                }
            }
            if let Err(delay) = principals.check(principal, now) {
                wait = Some(wait.map_or(delay, |w| w.max(delay)));
            }
        }
        if let Some(wait) = wait {
            // Every lock is dropped here (guards goes out of scope) without
            // a single record having happened: a refusal charges nothing.
            return Err(wait);
        }
        for ((_, _, destinations), guard) in grouped.iter().zip(guards.iter_mut()) {
            let (outputs, principals) = &mut **guard;
            for destination in destinations {
                outputs.record(destination, now);
            }
            principals.record(principal, now);
        }
        drop(guards);
        Ok(SetCharge {
            parts: grouped
                .into_iter()
                .map(|(_, limiter, destinations)| (limiter, destinations))
                .collect(),
            principal: principal.to_owned(),
            at: now,
        })
    }

    /// Tracked (outputs, principals) — the bound is the cap.
    #[must_use]
    pub fn tracked(&self) -> (usize, usize) {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        (guard.0.len(), guard.1.len())
    }
}

/// Exactly what [`TakeLimiter::admit_across`] charged: which limiter, which
/// destinations on it, the one principal, and the instant (#308 review A6).
/// Kept until the take reaches the engine; [`Self::refund`] undoes the
/// charge on every unsuccessful exit after admission (review A7), so only a
/// set that actually reached the engine stays charged, exactly as a single
/// take's [`TakeLimiter::refund`] already does. Dropping a `SetCharge`
/// without calling `refund` leaves the charge in place (the set DID admit);
/// callers that must refund on every exit unless committed use
/// [`SetChargeGuard`].
#[derive(Debug)]
pub struct SetCharge<'a> {
    parts: Vec<(&'a TakeLimiter, Vec<String>)>,
    principal: String,
    at: Instant,
}

impl SetCharge<'_> {
    /// Give back every destination and principal slot this charge recorded,
    /// on every participating limiter, exactly once each (#308 review A7):
    /// a set refused after admission (encoder capacity, idempotency
    /// capacity/conflict/replay, a lease failure, a failed enqueue) must
    /// not consume the budget a set that never reached the engine would
    /// otherwise have burned. Each limiter is locked once for its own
    /// refund; no two `SetCharge`s alias the same limiter's destinations
    /// without each owning its own charge, so a double-refund of one
    /// take-slot cannot happen through this type.
    pub fn refund(self) {
        for (limiter, destinations) in &self.parts {
            limiter.refund_many(destinations, &self.principal, self.at);
        }
    }
}

/// An RAII guard around a [`SetCharge`]: refunds it on drop unless
/// [`Self::commit`] already consumed it (#308 review A7). Use this instead
/// of calling [`SetCharge::refund`] by hand on every early-return branch of
/// an admission path with several exits: a branch added later that forgets
/// an explicit refund call still refunds correctly when the guard drops.
pub struct SetChargeGuard<'a> {
    charge: Option<SetCharge<'a>>,
}

impl<'a> SetChargeGuard<'a> {
    /// Wrap `charge` for RAII refund-on-drop.
    #[must_use]
    pub fn new(charge: SetCharge<'a>) -> Self {
        Self {
            charge: Some(charge),
        }
    }

    /// The take reached the engine: keep the charge (no refund on drop).
    pub fn commit(mut self) {
        self.charge.take();
    }
}

impl Drop for SetChargeGuard<'_> {
    fn drop(&mut self) {
        if let Some(charge) = self.charge.take() {
            charge.refund();
        }
    }
}

/// Bounded temporary-return operations, separate from persistent takes.
pub mod return_leases;

/// The control-plane state of output routing (installed via
/// [`crate::AppState::with_output_routing`]).
pub struct OutputRoutingControl {
    /// The engine seam.
    pub routing: SharedOutputRouting,
    /// The take rate limits.
    pub limiter: TakeLimiter,
    /// Volatile formatted-return operations for this router only.
    pub returns: Arc<return_leases::Registry>,
    /// The take-scoped idempotency store. It alone owns the replay decision
    /// of `POST /routing/output/take`: the route does not use the
    /// process-global [`crate::concurrency::IdempotencyStore`], so a foreign
    /// `release`/`rebind` of the same raw string there (as switcher,
    /// discovery and command submission do) can never change a take's replay.
    /// Keys arrive already scoped by principal, method and path (the
    /// [`crate::concurrency::IdempotencyKey`] extractor), so two principals'
    /// equal raw keys are two takes.
    records: Mutex<TakeStore>,
    /// Subtitle re-patch outcomes, bounded and in swap order (#345 F2).
    subtitles: SubtitlePersist,
}

impl std::fmt::Debug for OutputRoutingControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputRoutingControl")
            .finish_non_exhaustive()
    }
}

impl OutputRoutingControl {
    /// Wrap an engine seam.
    #[must_use]
    pub fn new(routing: SharedOutputRouting) -> Self {
        Self {
            routing,
            limiter: TakeLimiter::default(),
            returns: Arc::default(),
            records: Mutex::new(TakeStore::new(
                MAX_TAKE_RECORDS,
                MAX_TAKE_RECORDS_PER_PRINCIPAL,
            )),
            subtitles: SubtitlePersist::default(),
        }
    }

    fn records(&self) -> std::sync::MutexGuard<'_, TakeStore> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The replay of a take key already reserved, without reserving (lets the
    /// route answer a retry before its rate limits and existence checks).
    #[must_use]
    pub fn replay(&self, key: &str) -> Option<TakeReplay> {
        self.records().replay(key)
    }

    /// The replay of `key` together with the take it recorded (output API id,
    /// video feed and audio choice), so a replay can be bound to its request
    /// (#342 review A1).
    #[must_use]
    pub fn replay_with_take(&self, key: &str) -> Option<(TakeReplay, PendingTake)> {
        let records = self.records();
        let record = records.by_key.get(key)?;
        Some((
            TakeReplay {
                operation_id: record.operation_id.clone(),
                outcome: record.outcome.clone(),
            },
            record.take.clone(),
        ))
    }

    /// Reserve `key` for a take of `pending` charged to `principal` (the
    /// authenticated key id): fresh, replay of the key's own operation, or
    /// capacity. Under pressure the oldest settled record is evicted (the
    /// principal's own first, at its per-principal cap); a pending record never
    /// is. The record exists before the enqueue, so an outcome never beats it.
    pub fn reserve_take(
        &self,
        key: &str,
        principal: &str,
        pending: PendingTake,
    ) -> TakeReservation {
        self.records().reserve(key, principal, pending)
    }

    /// Free `key` after its own take failed to enqueue (busy/unroutable), but
    /// only if it still names `op`.
    pub fn release_take(&self, key: &str, op: &crate::command::OperationId) {
        self.records().release(key, op);
    }

    /// Record a terminal outcome on its take; returns the take it settles,
    /// if it was taken through this control plane.
    pub fn settle(&self, outcome: &OutputOutcome) -> Option<PendingTake> {
        if outcome.operation_id.is_empty() {
            return None;
        }
        self.records().settle(
            &outcome.operation_id,
            RecordedOutcome {
                outcome: outcome.outcome.clone(),
                tick: outcome.tick,
            },
        )
    }

    /// The recorded terminal outcome of `operation_id`, once known.
    #[must_use]
    pub fn outcome_of(&self, operation_id: &str) -> Option<RecordedOutcome> {
        self.records()
            .record(operation_id)
            .and_then(|r| r.outcome.clone())
    }

    /// The API id of a tracked take that has no outcome yet.
    #[must_use]
    pub fn pending_api_id(&self, operation_id: &str) -> Option<String> {
        self.records()
            .record(operation_id)
            .filter(|r| r.outcome.is_none())
            .map(|r| r.take.api_id.clone())
    }

    /// Take records held (bounded by [`MAX_TAKE_RECORDS`]).
    #[must_use]
    pub fn records_len(&self) -> usize {
        self.records().by_key.len()
    }

    fn subtitle_queue(&self) -> std::sync::MutexGuard<'_, SubtitleQueue> {
        self.subtitles
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Apply a subtitle re-patch and queue its outcome, all under ONE
    /// serialization (slice F #345 part F2, review COR-1/AUZ-1/AUZ-2/INV-3/
    /// INV-4): capacity is checked BEFORE the engine is asked (a full queue
    /// refuses without changing any route), and the engine swap, the take's
    /// settlement and the enqueue happen in the same critical section, so the
    /// queue order is the swap order. The engine call is wait-free (an RCU
    /// swap), so the lock is held for no client and no I/O.
    pub fn take_subtitles(&self, request: SubtitleTakeRequest, api_id: &str) -> SubtitleAdmission {
        let mut queue = self.subtitle_queue();
        let capacity = self
            .subtitles
            .capacity
            .load(std::sync::atomic::Ordering::Relaxed);
        if queue.pending >= capacity {
            return SubtitleAdmission::Full;
        }
        let slots = request.slots.clone();
        let operation_id = request.operation_id.clone();
        let output = request.output.clone();
        let (outcome, tick) = match self.routing.try_take_subtitles(request) {
            Ok(tick) => (SUBTITLE_APPLIED, tick),
            Err(SubtitleTakeError::NotInRun) => (SUBTITLE_NOT_IN_RUN, 0),
            Err(SubtitleTakeError::Busy) => return SubtitleAdmission::Busy,
        };
        let outcome = OutputOutcome {
            operation_id,
            output,
            tick,
            outcome: outcome.to_owned(),
            feed: None,
            audio: None,
        };
        self.settle(&outcome);
        queue.next_seq = queue.next_seq.wrapping_add(1);
        let seq = queue.next_seq;
        queue.pending = queue.pending.saturating_add(1);
        queue.jobs.push_back(SubtitleJob {
            seq,
            api_id: api_id.to_owned(),
            slots,
            outcome: outcome.clone(),
        });
        drop(queue);
        self.subtitles.wake.notify_one();
        SubtitleAdmission::Queued(outcome)
    }

    /// Subtitle outcomes queued or being persisted (bounded by the capacity,
    /// [`MAX_PENDING_SUBTITLE_PERSISTS`] by default).
    #[must_use]
    pub fn subtitle_persist_pending(&self) -> usize {
        self.subtitle_queue().pending
    }

    /// Test seam (review INV3-2): shrink the subtitle persistence capacity
    /// so a test reaches the bound within the take limits. Clamped to
    /// `1..=`[`MAX_PENDING_SUBTITLE_PERSISTS`] (never above the documented
    /// ceiling). Only with the test-only `_test-seams` feature, which no
    /// release build enables (CI "release-feature guard").
    #[cfg(feature = "_test-seams")]
    pub fn set_subtitle_persist_capacity(&self, capacity: usize) {
        self.subtitles.capacity.store(
            capacity.clamp(1, MAX_PENDING_SUBTITLE_PERSISTS),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Start the single serial subtitle persistence worker once (lazily, on
    /// the first take: a take always runs on the async runtime).
    pub fn ensure_subtitle_worker(self: &Arc<Self>, state: &crate::AppState) {
        let mut queue = self.subtitle_queue();
        if queue.worker {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        queue.worker = true;
        drop(queue);
        let state = state.clone();
        let control = Arc::clone(self);
        runtime.spawn(Box::pin(subtitle_worker(state, control)));
    }
}

/// The outcome of an applied subtitle re-patch on `route.output`.
pub const SUBTITLE_APPLIED: &str = "subtitle:applied";
/// The outcome of a re-patch the running engine does not sample (the output
/// is not in this run, or the slot was declared after the run started).
pub const SUBTITLE_NOT_IN_RUN: &str = "subtitle:refused:not-in-run";

/// Subtitle outcomes waiting for (or in) persistence, in total: a take that
/// would exceed it is refused before the engine is asked (503, nothing
/// changed).
pub const MAX_PENDING_SUBTITLE_PERSISTS: usize = 16;

/// What [`OutputRoutingControl::take_subtitles`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtitleAdmission {
    /// Applied (or refused `not-in-run`) and queued in swap order.
    Queued(OutputOutcome),
    /// The persistence queue is full: refused, the engine was not asked.
    Full,
    /// No running run (between runs, or the run ended): refused.
    Busy,
}

/// One queued subtitle outcome.
#[derive(Debug)]
struct SubtitleJob {
    /// Monotonic, assigned under the same lock as the engine swap.
    seq: u64,
    api_id: String,
    slots: Vec<(usize, Option<String>)>,
    outcome: OutputOutcome,
}

#[derive(Debug, Default)]
struct SubtitleQueue {
    next_seq: u64,
    /// Jobs queued plus jobs the worker is persisting now.
    pending: usize,
    jobs: VecDeque<SubtitleJob>,
    worker: bool,
}

/// The bounded, ordered subtitle persistence queue.
#[derive(Debug)]
struct SubtitlePersist {
    queue: Mutex<SubtitleQueue>,
    wake: tokio::sync::Notify,
    capacity: std::sync::atomic::AtomicUsize,
}

impl Default for SubtitlePersist {
    fn default() -> Self {
        Self {
            queue: Mutex::new(SubtitleQueue::default()),
            wake: tokio::sync::Notify::new(),
            capacity: std::sync::atomic::AtomicUsize::new(MAX_PENDING_SUBTITLE_PERSISTS),
        }
    }
}

/// Slot → source, per output config id.
type SlotSources = Vec<(usize, Option<String>)>;

/// The last source of every (output, slot) named in `jobs`, applied in
/// sequence order (the highest sequence wins), per output config id.
fn coalesce(jobs: &[SubtitleJob]) -> Vec<(String, SlotSources)> {
    let mut ordered: Vec<&SubtitleJob> = jobs.iter().collect();
    ordered.sort_by_key(|job| job.seq);
    let mut out: Vec<(String, std::collections::BTreeMap<usize, Option<String>>)> = Vec::new();
    for job in ordered {
        if job.outcome.outcome != SUBTITLE_APPLIED {
            continue;
        }
        if !out.iter().any(|(o, _)| *o == job.outcome.output) {
            out.push((
                job.outcome.output.clone(),
                std::collections::BTreeMap::new(),
            ));
        }
        if let Some((_, slots)) = out.iter_mut().find(|(o, _)| *o == job.outcome.output) {
            for (slot, source) in &job.slots {
                slots.insert(*slot, source.clone());
            }
        }
    }
    out.into_iter()
        .map(|(output, slots)| (output, slots.into_iter().collect()))
        .collect()
}

/// The single serial consumer: drain every queued outcome, persist the
/// coalesced latest slot sources (one commit per output, under the
/// config-mutation lock), then publish the outcomes on `route.output` in
/// swap order and free their capacity.
async fn subtitle_worker(state: crate::AppState, control: Arc<OutputRoutingControl>) {
    loop {
        let batch: Vec<SubtitleJob> = control.subtitle_queue().jobs.drain(..).collect();
        if batch.is_empty() {
            control.subtitles.wake.notified().await;
            continue;
        }
        for (output, slots) in coalesce(&batch) {
            if let Err(error) = persist_subtitle_routes(&state, &output, &slots).await {
                tracing::warn!(%error, %output, "subtitle re-patch applied but not persisted");
            }
        }
        let done = batch.len();
        for job in batch {
            state
                .engine
                .publish_event(multiview_events::Event::RouteOutput(
                    multiview_events::RouteOutputEvent {
                        output: job.api_id,
                        operation_id: job.outcome.operation_id,
                        tick: job.outcome.tick,
                        outcome: job.outcome.outcome,
                    },
                ));
        }
        let mut queue = control.subtitle_queue();
        queue.pending = queue.pending.saturating_sub(done);
    }
}

/// Start the outcome relay: one OS thread blocks on the engine's outcome
/// receiver and hands each outcome to a bounded async channel; one task
/// records it, publishes `route.output` and persists an `applied` take. A full
/// async channel blocks only the relay thread, never the engine (whose own
/// outcome channel drops when full).
pub(crate) fn spawn_outcome_relay(state: &crate::AppState, control: &Arc<OutputRoutingControl>) {
    let Some(rx) = control.routing.subscribe_outcomes() else {
        return;
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        tracing::warn!("output routing: no async runtime; take outcomes are not relayed");
        return;
    };
    let (tx, mut async_rx) = tokio::sync::mpsc::channel::<OutputOutcome>(64);
    let spawned = std::thread::Builder::new()
        .name("route-outcomes".to_owned())
        .spawn(move || {
            while let Ok(outcome) = rx.recv() {
                if tx.blocking_send(outcome).is_err() {
                    return;
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "output routing: outcome relay thread did not start");
        return;
    }
    let state = state.clone();
    let control = Arc::clone(control);
    runtime.spawn(async move {
        while let Some(outcome) = async_rx.recv().await {
            relay_one(&state, &control, outcome).await;
        }
    });
}

async fn relay_one(
    state: &crate::AppState,
    control: &OutputRoutingControl,
    outcome: OutputOutcome,
) {
    let settled = control.settle(&outcome);
    let api_id = match &settled {
        Some(pending) => Some(pending.api_id.clone()),
        None => crate::routes::routing::api_id_of(state, &outcome.output),
    };
    let Some(api_id) = api_id else {
        return;
    };
    // ABUSE-1: whatever moved the output (a take, an engine fallback), its
    // cast tokens must still be readable by their owners.
    // Relayed at once (not on the 5 s sweep): a feed the gate did not clear
    // moves the output's generation and re-authorizes its tokens first.
    crate::cast_streams::reauth::on_outcome(state, &outcome);
    // The feed to persist rides the outcome itself, so an `applied` persists
    // whether or not this process still holds the take's record. An
    // audio-only take (its record says so) keeps the persisted video.
    // A boot take (operation id `boot:…`, see [`is_boot_take`]) re-applies the
    // persisted state at run start: its outcome is NEVER persisted (applied or
    // not), so it can neither rewrite nor delete the operator's row. A take
    // by the cast API (`cast:…`, see [`is_cast_take`]) is not persisted
    // either: it lasts as long as its cast stream.
    if outcome.outcome == "applied" && persists_when_applied(&outcome.operation_id) {
        let audio_only = settled.as_ref().is_some_and(|p| p.feed.is_none());
        let feed = if audio_only {
            None
        } else {
            outcome
                .feed
                .clone()
                .or_else(|| settled.as_ref().and_then(|p| p.feed.clone()))
        };
        if let Some(feed) = &feed {
            state.cast_streams.release_moved(&outcome.output, feed);
        }
        let audio = outcome
            .audio
            .clone()
            .or_else(|| settled.as_ref().and_then(|p| p.audio.clone()))
            .map(|a| a.audio_feed());
        if feed.is_some() || audio.is_some() {
            if let Err(error) =
                persist_route(state, &outcome.output, feed.as_ref(), audio.as_ref()).await
            {
                tracing::warn!(%error, output = %api_id, "output routing: applied take not persisted");
            }
        }
    }
    state
        .engine
        .publish_event(multiview_events::Event::RouteOutput(
            multiview_events::RouteOutputEvent {
                output: api_id,
                operation_id: outcome.operation_id,
                tick: outcome.tick,
                outcome: outcome.outcome,
            },
        ));
}

/// Persist `feed` as `output`'s `[[routing.output]]` entry (Program removes
/// it, unless the boot file routes that output elsewhere: then an explicit
/// Program row is kept so a restart does not re-seed the boot row), under the
/// config-mutation lock `apply-layout` uses. Called only after the engine
/// reported `applied`. Start-up carries these rows (store-backed, #329).
/// Keeps the row's audio.
///
/// # Errors
/// The accepted document cannot be read, validated or committed.
pub async fn persist_feed(
    state: &crate::AppState,
    output: &str,
    feed: &RoutedFeed,
) -> crate::ControlResult<()> {
    persist_route(state, output, Some(feed), None).await
}

/// Persist an applied take on `output`'s `[[routing.output]]` row: `video`
/// replaces its video feed and `audio` its audio feed (`None` keeps each).
/// A row that ends on Program video and `follow` audio is removed (absent =
/// default, today's behaviour). Under the config-mutation lock.
///
/// # Errors
/// The accepted document cannot be read, validated or committed.
pub async fn persist_route(
    state: &crate::AppState,
    output: &str,
    video: Option<&RoutedFeed>,
    audio: Option<&AudioFeed>,
) -> crate::ControlResult<()> {
    if state.boot_model.is_none() {
        return Ok(());
    }
    let _mutation = state.lock_config_mutation().await;
    let mut config: multiview_config::MultiviewConfig =
        serde_json::from_value(crate::boot_model::current_desired_config(state)?)
            .map_err(|e| crate::ControlError::Repository(format!("desired configuration: {e}")))?;
    let program = config
        .programs
        .first()
        .map_or(multiview_config::MAIN_PROGRAM, |p| p.id.as_str())
        .to_owned();
    // Only the output rows change: an absent table stays free of desugared
    // cell/audio rows (a later layout edit must not meet stale crosspoints).
    let mut table = config.routing.take().unwrap_or_default();
    let previous = table
        .output
        .iter()
        .position(|xp| xp.output == output)
        .map(|i| table.output.remove(i));
    let (kept_video, kept_audio) = previous.map_or((VideoFeed::PROGRAM, AudioFeed::Follow), |xp| {
        (xp.effective_video(), xp.audio)
    });
    let applied_cell = match video {
        Some(RoutedFeed::Cell(binding)) => Some(binding),
        _ => None,
    };
    let video = video.map_or(kept_video, RoutedFeed::video_feed);
    let audio = audio.cloned().unwrap_or(kept_audio);
    // A start-up seeds an output with no accepted row from the BOOT file's
    // row (#329), so a take back to Program (and `follow`) must stay explicit
    // when the boot file routes that output elsewhere — or a restart would
    // undo it.
    let boot_seeds_other = state.boot_model.as_ref().is_some_and(|model| {
        model.loaded().routing.as_ref().is_some_and(|t| {
            t.output.iter().any(|xp| {
                xp.output == output
                    && (xp.effective_video() != VideoFeed::PROGRAM || !xp.audio.is_follow())
            })
        })
    });
    if video != VideoFeed::PROGRAM || !audio.is_follow() || boot_seeds_other {
        let mut xp = multiview_config::OutputCrosspoint::program(output, program);
        if video != VideoFeed::PROGRAM {
            xp.video = Some(video);
        }
        xp.audio = audio;
        table.output.push(xp);
    }
    // Otherwise Program + follow removes the entry (absent = the default).
    let empty = table.output.is_empty()
        && table.video.is_empty()
        && table.audio.is_empty()
        && table.subtitle.is_empty()
        && table.max_aux_canvases.is_none();
    config.routing = (!empty).then_some(table);
    config
        .validate()
        .map_err(|e| crate::ControlError::Validation(e.to_string()))?;
    let layouts = crate::boot_model::layout_library(state)?;
    if let Some(binding) = applied_cell {
        // Don't let a delayed outcome authorize the newer owner on restart.
        let owners = crate::boot_model::output_cell_owners(&config, &layouts)?;
        if !owners.iter().any(|(id, addr, owner)| {
            id == output && addr == binding.address.as_ref() && *owner == binding.input
        }) {
            return Err(crate::ControlError::Conflict(
                "cell changed before route persistence".into(),
            ));
        }
    }
    crate::boot_model::commit_desired(state, config, layouts).await
}

/// Persist an applied subtitle re-patch (slice F #345 part F2): each named
/// slot's `slots.subtitle[i].source` of the output whose config id is
/// `output`, under the config-mutation lock, exactly as an applied video take
/// is persisted ([`persist_route`]). Start-up builds each slot's route from
/// it, so a restart starts from the persisted source. A slot the accepted
/// output no longer declares is skipped (the take was validated against the
/// state it read).
///
/// # Errors
/// The accepted document cannot be read, validated or committed.
pub async fn persist_subtitle_routes(
    state: &crate::AppState,
    output: &str,
    slots: &[(usize, Option<String>)],
) -> crate::ControlResult<()> {
    if state.boot_model.is_none() {
        return Ok(());
    }
    let _mutation = state.lock_config_mutation().await;
    let mut config: multiview_config::MultiviewConfig =
        serde_json::from_value(crate::boot_model::current_desired_config(state)?)
            .map_err(|e| crate::ControlError::Repository(format!("desired configuration: {e}")))?;
    let Some(target) = config.outputs.iter_mut().find(|o| o.id() == output) else {
        return Ok(());
    };
    let Some(declared) = target.slots_mut().as_mut() else {
        return Ok(());
    };
    let mut changed = false;
    for (slot, source) in slots {
        if let Some(entry) = declared.subtitle.get_mut(*slot) {
            if entry.source != *source {
                entry.source.clone_from(source);
                changed = true;
            }
        }
    }
    if !changed {
        return Ok(());
    }
    config
        .validate()
        .map_err(|e| crate::ControlError::Validation(e.to_string()))?;
    // Only a slot's body changed, never the output list: keep the accepted
    // output identities (an id-less output's body edit must not re-derive
    // them).
    crate::boot_model::commit_keeping_output_ids(state, config).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An engine without set support (the trait default) refuses a set
    /// whole instead of half-applying it (#308).
    #[test]
    fn the_default_set_seam_refuses_unroutable() {
        struct NoSets;
        impl OutputRouting for NoSets {
            fn plan(&self, _: &str, _: &RoutedFeed) -> Result<PlanCost, PlanRefusal> {
                Err(PlanRefusal::OutputKindUnroutable)
            }
            fn plan_audio(
                &self,
                _: &str,
                _: Option<&RoutedFeed>,
                _: Option<&RoutedAudio>,
            ) -> Result<AudioPlanCost, PlanRefusal> {
                Err(PlanRefusal::OutputKindUnroutable)
            }
            fn try_take(&self, _: OutputTakeRequest) -> Result<(), TakeSubmitError> {
                Ok(())
            }
            fn snapshot(&self) -> Option<RoutingLive> {
                None
            }
            fn subscribe_outcomes(&self) -> Option<std::sync::mpsc::Receiver<OutputOutcome>> {
                None
            }
        }
        let set = OutputTakeSet {
            operation_id: "op".into(),
            principal: "p".into(),
            members: vec![OutputTakeRequest {
                operation_id: String::new(),
                output: "out".into(),
                video: Some(RoutedFeed::Program),
                audio: None,
                layout: None,
                principal: String::new(),
            }],
            arm: Some(Arc::new(multiview_engine::patch_set::SetArm::new())),
        };
        assert_eq!(NoSets.try_take_set(set), Err(TakeSubmitError::Unroutable));
    }

    #[test]
    fn per_principal_state_is_bounded_by_the_lru_cap() {
        let limiter = TakeLimiter::new(4, 16);
        let now = Instant::now();
        for i in 0..1000 {
            let _ = limiter.admit("out", &format!("p{i}"), now + Duration::from_secs(i));
        }
        let (outputs, principals) = limiter.tracked();
        assert_eq!(principals, 16, "the principal map never exceeds its cap");
        assert_eq!(outputs, 1);
        for i in 0..1000 {
            let _ = limiter.admit(&format!("o{i}"), "p", now + Duration::from_secs(2000 + i));
        }
        assert_eq!(
            limiter.tracked().0,
            4,
            "the output map never exceeds its cap"
        );
    }

    #[test]
    fn two_per_output_and_ten_per_principal_per_second() {
        let limiter = TakeLimiter::default();
        let t0 = Instant::now();
        assert!(limiter.admit("a", "p", t0).is_ok());
        assert!(limiter.admit("a", "p", t0).is_ok());
        let retry = limiter.admit("a", "p", t0).unwrap_err();
        assert!(retry <= RATE_WINDOW && retry > Duration::ZERO);
        assert!(limiter.admit("a", "p", t0 + RATE_WINDOW).is_ok());
        let t1 = t0 + Duration::from_secs(10);
        for i in 0..10 {
            assert!(limiter.admit(&format!("x{i}"), "q", t1).is_ok());
        }
        assert!(limiter.admit("y", "q", t1).is_err());
    }

    /// #308 review A6: `admit_across` locks every participating limiter and
    /// checks-then-records atomically, so a single-output `admit` racing a
    /// `admit_across` set naming the SAME limiter and output can never both
    /// pass the output's last slot. One output's limit is 2; it is already
    /// at 1 use (one prior single take), so exactly one slot remains. Two
    /// threads race for it at the same instant with a `Barrier`: one is a
    /// plain `admit` (as a single-output take), the other an
    /// `admit_across` touching the same destination (as a set). Exactly one
    /// must succeed, and the output's recorded use count must never exceed
    /// the limit — repeated for many rounds (fresh limiter and instant each
    /// round) to make a races-both-through window visible if the locking
    /// were not atomic.
    #[test]
    fn set_and_single_take_admission_on_one_output_is_mutually_exclusive() {
        for round in 0..200_u64 {
            let limiter = Arc::new(TakeLimiter::new(8, 8));
            let now = Instant::now() + Duration::from_secs(round * 10);
            // Pre-charge the output to 1 of its 2 slots (as a prior single
            // take would), leaving exactly one slot for the race.
            assert!(limiter.admit("out-0", "pre", now).is_ok());

            let barrier = Arc::new(std::sync::Barrier::new(2));
            let single_limiter = Arc::clone(&limiter);
            let single_barrier = Arc::clone(&barrier);
            let single = std::thread::spawn(move || {
                single_barrier.wait();
                single_limiter.admit("out-0", "single-principal", now)
            });

            let set_limiter = Arc::clone(&limiter);
            let set_barrier = Arc::clone(&barrier);
            let set = std::thread::spawn(move || {
                let destinations = vec!["out-0".to_owned()];
                let parts = [(&*set_limiter, destinations.as_slice())];
                set_barrier.wait();
                // A `SetCharge` with no `.refund()` call leaves its charge
                // in place (as a set that reached the engine would): this
                // test asserts mutual exclusion, not refund behaviour.
                TakeLimiter::admit_across(&parts, "set-principal", now).map(|_charge| ())
            });

            let single_ok = single.join().unwrap().is_ok();
            let set_ok = set.join().unwrap().is_ok();
            assert!(
                single_ok ^ set_ok,
                "round {round}: exactly one of the single take and the set \
                 must win the output's last slot (single={single_ok}, set={set_ok})"
            );
            // The output's window never exceeds its limit (2): the
            // pre-charge plus exactly one winner.
            let (outputs, _) = limiter.tracked();
            assert_eq!(outputs, 1, "round {round}: still one tracked output");
            // A fresh request at the same instant is now refused on both
            // paths (the window is full): confirms the count really is 2,
            // never 3.
            assert!(
                limiter.admit("out-0", "overflow-check", now).is_err(),
                "round {round}: the output window must be exactly at its \
                 limit after the race, never over it"
            );
        }
    }

    /// #308 review A6: `admit_across` spanning TWO distinct limiters (as a
    /// mixed set touching `patch_limiter` and an output's `control.limiter`)
    /// locks both before checking either, so a concurrent `admit_across` set
    /// and a concurrent single-output `admit` on the shared output limiter
    /// still observe exactly one winner for the output's last slot, the
    /// same guarantee as the single-limiter case above, repeated for many
    /// rounds.
    #[test]
    fn two_limiter_set_admission_is_still_mutually_exclusive_with_a_single_take() {
        for round in 0..100_u64 {
            let mixer_limiter = TakeLimiter::new(8, 8);
            let output_limiter = Arc::new(TakeLimiter::new(8, 8));
            let now = Instant::now() + Duration::from_secs(round * 10);
            assert!(output_limiter.admit("out-0", "pre", now).is_ok());

            let barrier = Arc::new(std::sync::Barrier::new(2));
            let single_limiter = Arc::clone(&output_limiter);
            let single_barrier = Arc::clone(&barrier);
            let single = std::thread::spawn(move || {
                single_barrier.wait();
                single_limiter.admit("out-0", "single-principal", now)
            });

            let set_barrier = Arc::clone(&barrier);
            let mixer_destinations = vec!["me1.in4".to_owned()];
            let output_destinations = vec!["out-0".to_owned()];
            let parts = [
                (&mixer_limiter, mixer_destinations.as_slice()),
                (&*output_limiter, output_destinations.as_slice()),
            ];
            set_barrier.wait();
            let set_ok = TakeLimiter::admit_across(&parts, "set-principal", now).is_ok();

            let single_ok = single.join().unwrap().is_ok();
            assert!(
                single_ok ^ set_ok,
                "round {round}: exactly one winner (single={single_ok}, set={set_ok})"
            );
            assert!(
                output_limiter
                    .admit("out-0", "overflow-check", now)
                    .is_err(),
                "round {round}: the output window must be at its limit, never over it"
            );
        }
    }

    #[test]
    fn take_records_are_bounded_and_fail_closed_without_eviction() {
        let mut store = TakeStore::new(3, 3);
        let pending = || PendingTake {
            api_id: "o".to_owned(),
            feed: Some(RoutedFeed::Program),
            audio: None,
            subtitles: None,
        };
        let mut ops = Vec::new();
        for i in 0..3 {
            let TakeReservation::Fresh(op) = store.reserve(&format!("k{i}"), "p", pending()) else {
                panic!("fresh");
            };
            ops.push(op);
        }
        assert_eq!(
            store.reserve("k9", "p", pending()),
            TakeReservation::Capacity
        );
        assert_eq!(store.by_key.len(), 3);
        for (i, op) in ops.iter().enumerate() {
            let Some(replay) = store.replay(&format!("k{i}")) else {
                panic!("k{i} evicted");
            };
            assert_eq!(&replay.operation_id, op);
        }
        // A release with a stale op is a no-op; the owner's frees the key.
        store.release("k0", &crate::command::OperationId::new());
        assert!(store.replay("k0").is_some());
        store.release("k0", &ops[0]);
        assert!(store.replay("k0").is_none() && store.record(ops[0].as_str()).is_none());
        assert!(matches!(
            store.reserve("k9", "p", pending()),
            TakeReservation::Fresh(_)
        ));
    }

    fn pending_take() -> PendingTake {
        PendingTake {
            api_id: "o".to_owned(),
            feed: Some(RoutedFeed::Program),
            audio: None,
            subtitles: None,
        }
    }

    fn fresh(store: &mut TakeStore, key: &str, principal: &str) -> crate::command::OperationId {
        match store.reserve(key, principal, pending_take()) {
            TakeReservation::Fresh(op) => op,
            other => panic!("{key}: expected fresh, got {other:?}"),
        }
    }

    fn settle(store: &mut TakeStore, op: &crate::command::OperationId) {
        assert!(store
            .settle(
                op.as_str(),
                RecordedOutcome {
                    outcome: "applied".to_owned(),
                    tick: 1,
                },
            )
            .is_some());
    }

    #[test]
    fn one_principal_filling_its_cap_cannot_block_another() {
        let mut store = TakeStore::new(100, 4);
        for i in 0..4 {
            fresh(&mut store, &format!("a{i}"), "alice");
        }
        // All of alice's records are pending: alice fails closed …
        assert_eq!(
            store.reserve("a-more", "alice", pending_take()),
            TakeReservation::Capacity
        );
        // … and bob is unaffected.
        fresh(&mut store, "b0", "bob");
        // Every alice key still replays its own operation while pending.
        for i in 0..4 {
            assert!(store.replay(&format!("a{i}")).is_some());
        }
    }

    #[test]
    fn a_principal_at_its_cap_evicts_its_own_oldest_settled_record_first() {
        let mut store = TakeStore::new(100, 3);
        let bob = fresh(&mut store, "b0", "bob");
        settle(&mut store, &bob);
        let a0 = fresh(&mut store, "a0", "alice");
        let a1 = fresh(&mut store, "a1", "alice");
        fresh(&mut store, "a2", "alice");
        settle(&mut store, &a1);
        settle(&mut store, &a0);
        // Alice is at her cap: her OWN oldest settled (a0, reserved first) is
        // evicted, not bob's older settled record and not her pending a2.
        fresh(&mut store, "a3", "alice");
        assert!(
            store.replay("a0").is_none(),
            "alice's oldest settled evicted"
        );
        assert!(store.replay("a1").is_some());
        assert!(store.replay("a2").is_some(), "pending never evicted");
        assert!(store.replay("b0").is_some(), "another principal untouched");
        assert_eq!(store.by_key.len(), 4);
    }

    #[test]
    fn settled_records_are_evicted_oldest_first_at_the_global_cap_and_pending_never() {
        let mut store = TakeStore::new(4, 4);
        let k0 = fresh(&mut store, "k0", "p0");
        fresh(&mut store, "k1", "p1");
        let k2 = fresh(&mut store, "k2", "p2");
        fresh(&mut store, "k3", "p3");
        settle(&mut store, &k2);
        settle(&mut store, &k0);
        // Full: the oldest SETTLED by reservation order (k0) goes first.
        fresh(&mut store, "k4", "p4");
        assert!(store.replay("k0").is_none());
        assert!(store.record(k0.as_str()).is_none(), "both indexes cleared");
        fresh(&mut store, "k5", "p5");
        assert!(store.replay("k2").is_none());
        // Only pending records remain: fail closed, nothing evicted.
        assert_eq!(
            store.reserve("k6", "p6", pending_take()),
            TakeReservation::Capacity
        );
        for key in ["k1", "k3", "k4", "k5"] {
            assert!(store.replay(key).is_some(), "{key} pending, kept");
        }
        // A replay of an evicted key is a new take (the documented trade-off).
        assert_eq!(store.by_key.len(), 4);
        assert!(store.held.len() <= 4, "per-principal counts are bounded");
    }

    /// PR #352 review (MEDIUM, abuse): the eviction age is the reservation
    /// order and never wraps — near `u64::MAX` the oldest settled record by
    /// reservation (not by settling) is evicted, and an exhausted sequence
    /// fails closed (`idempotency-capacity`) without evicting anything.
    #[test]
    fn eviction_follows_reservation_order_and_the_age_never_wraps() {
        let mut store = TakeStore::starting_at(3, 3, u64::MAX - 4);
        let k0 = fresh(&mut store, "k0", "p");
        fresh(&mut store, "k1", "p");
        let k2 = fresh(&mut store, "k2", "p");
        // Settled newest-first: reservation order, not settling order, wins.
        settle(&mut store, &k2);
        settle(&mut store, &k0);
        fresh(&mut store, "k3", "p");
        assert!(
            store.replay("k0").is_none(),
            "the oldest reserved settled goes"
        );
        assert!(store.replay("k2").is_some());
        assert_eq!(store.next_seq, u64::MAX);
        // The sequence is exhausted: fail closed, nothing evicted (a wrap
        // would give the next record age 0, the oldest of all).
        assert_eq!(
            store.reserve("k4", "p", pending_take()),
            TakeReservation::Capacity
        );
        for key in ["k1", "k2", "k3"] {
            assert!(store.replay(key).is_some(), "{key} kept");
        }
        assert_eq!(store.by_key.len(), 3);
        // A replay still answers from its record.
        assert!(matches!(
            store.reserve("k2", "p", pending_take()),
            TakeReservation::Replay(_)
        ));
    }

    #[test]
    fn bus_names_round_trip() {
        for feed in [
            RoutedFeed::Program,
            RoutedFeed::Preview,
            RoutedFeed::Clean,
            RoutedFeed::Source("bars".into()),
        ] {
            assert_eq!(RoutedFeed::from_bus_name(&feed.bus_name()), Some(feed));
        }
    }

    #[test]
    fn routed_audio_labels_match_the_engine_and_persist_as_config_feeds() {
        let track = RoutedAudio::Track {
            name: "eng".into(),
            input: "cam".into(),
        };
        assert_eq!(track.label(), "track:eng");
        assert_eq!(track.audio_feed(), AudioFeed::Tracks(vec!["eng".into()]));
        assert_eq!(RoutedAudio::None.label(), "none");
        assert_eq!(
            RoutedAudio::Source("x".into()).audio_feed(),
            AudioFeed::Source("x".into())
        );
        assert_eq!(RoutedAudio::Follow.audio_feed(), AudioFeed::Follow);
    }

    #[test]
    fn clean_is_a_routed_picture_bus() {
        let clean = VideoFeed::Bus(multiview_config::OutputBus::Clean);
        assert_eq!(RoutedFeed::of(&clean), Some(RoutedFeed::Clean));
        assert_eq!(RoutedFeed::Clean.bus_name(), "clean");
        assert_eq!(RoutedFeed::Clean.video_feed(), clean);
    }
}
