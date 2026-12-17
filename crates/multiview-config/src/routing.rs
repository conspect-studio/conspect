//! Per-stream decoupled routing — the crosspoint table (ADR-0034 / RT-4).
//!
//! The broadcast **router + multiviewer crosspoint** model: inputs, layouts and
//! outputs are independent resources wired by **per-stream** crosspoints. An
//! input is a bundle of elementary streams (1+ video, multiple audio tracks,
//! subtitle/caption tracks, SCTE-35/KLV data, timecode), so a crosspoint
//! addresses **one elementary stream of one input** ([`StreamRef`]) and binds it
//! to a destination (a video cell, an audio bus channel / discrete track, a
//! subtitle layer, or an output ← program).
//!
//! The three TIER-1 → TIER-2 maps ([`RoutingTable::video`],
//! [`RoutingTable::audio`], [`RoutingTable::subtitle`]) are **independently
//! keyed**, so *breakaway* (video from input A, audio track 2 from input B,
//! subtitles from input C) falls out structurally — nothing forces the audio or
//! subtitle key to equal the video cell's key.
//!
//! ## Backward compatibility — the desugar
//!
//! The routing table is a **sugar-superset** of today's single-program config.
//! When a document carries no explicit `[routing]` block, the equivalent
//! crosspoints are **derived** from the existing fields
//! ([`crate::MultiviewConfig::routing_table`]):
//!
//! * each `[[cells]]` with a `source.input_id` →
//!   [`VideoCrosspoint`]`{ cell, StreamRef{ input_id, Video, Best } }`;
//! * each `[audio].routes` entry →
//!   [`AudioCrosspoint`]`{ target, StreamRef{ input_id, Audio, Best } }`
//!   (composing with — never contradicting — the existing [`crate::AudioRouting`]
//!   block, ADR-R005);
//! * each `[[outputs]]` → [`OutputCrosspoint`]`{ output, program: "main" }`
//!   (the single-program default until ADR-0030's `ProgramSet` lands).
//!
//! A v1/v2 document and its desugared v3 form therefore solve to **identical**
//! routing.
//!
//! ## Serde discipline (ADR-0010)
//!
//! [`StreamSelector`] is **internally tagged** by `by` (`#[serde(tag = "by")]`),
//! **never `untagged`** — the only encoding robust across the self-describing
//! JSON wire form and non-self-describing TOML. [`StreamRef`] composes
//! [`multiview_core::stream::StreamKind`] (adjacently tagged by `kind` /
//! `payload`, from RT-0).

use std::collections::HashSet;

use multiview_core::stream::StreamKind;
use serde::{Deserialize, Serialize};

use crate::error::ConfigError;

/// How a [`StreamRef`] picks **which** elementary stream of the requested
/// [`StreamKind`] to use, internally tagged by `by` (never `untagged`).
///
/// Resolution against the input's probed stream inventory happens at
/// **admission / runtime**, not config-time: a [`StreamSelector::Language`] or
/// [`StreamSelector::Index`] that does not (yet) resolve is **not** a config
/// error — the input may not have been probed, or the stream may appear after a
/// reconnect. Config-time validation only checks structural references
/// (the `input_id` and the destination exist).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StreamSelector {
    /// Select the stream at this container index **within its kind** (0-based).
    /// Fragile across re-probe / PMT-version bump / rendition reorder — the
    /// operator-visible reorder risk a stable id avoids.
    Index {
        /// The 0-based index among same-kind streams.
        index: usize,
    },
    /// Select the first stream whose BCP-47 / ISO-639 language tag matches
    /// (e.g. `"eng"`, `"fr-CA"`). The string is carried verbatim and validated
    /// against the input's inventory at admission, not here.
    Language {
        /// The requested BCP-47 / ISO-639 language tag.
        language: String,
    },
    /// Let the input pick its best stream of the requested kind (the default,
    /// and what the legacy desugar uses). The most permissive selector.
    Best,
    /// Select by a stable, kind-scoped id (`StableStreamId`, RT-0) — the
    /// reorder-proof key (TS PID / HLS group+name / general hash).
    StreamId {
        /// The stable stream id string (e.g. `"v/pid:256"`).
        id: String,
    },
}

impl Default for StreamSelector {
    /// The default selector is [`StreamSelector::Best`] — the most permissive,
    /// and the one the legacy desugar uses.
    fn default() -> Self {
        Self::Best
    }
}

impl StreamSelector {
    /// A by-index selector (mirrors the brief's `Index(usize)` shorthand).
    #[must_use]
    pub const fn index(index: usize) -> Self {
        Self::Index { index }
    }

    /// A by-language selector (mirrors the brief's `Language(String)`).
    #[must_use]
    pub const fn language(language: String) -> Self {
        Self::Language { language }
    }

    /// A by-stable-id selector (mirrors the brief's `StreamId(String)`).
    #[must_use]
    pub const fn stream_id(id: String) -> Self {
        Self::StreamId { id }
    }
}

/// The default selector for serde (`#[serde(default)]` needs a free function).
fn default_selector() -> StreamSelector {
    StreamSelector::Best
}

/// A reference to **one elementary stream of one input** — the
/// `StreamEndpoint = (input_id, StreamKind, selector)` of the brief.
///
/// This is the per-stream key a crosspoint binds its source to. The `kind`
/// composes [`multiview_core::stream::StreamKind`] (RT-0), so a crosspoint can
/// address a video, audio, subtitle, data (SCTE-35 / KLV) or timecode stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct StreamRef {
    /// The managed input id (`sources[].id`) this stream comes from.
    pub input_id: String,
    /// The canonical kind of the elementary stream (RT-0 `StreamKind`).
    pub kind: StreamKind,
    /// Which stream of that kind to use. Absent ⇒ [`StreamSelector::Best`].
    #[serde(default = "default_selector")]
    pub selector: StreamSelector,
}

impl StreamRef {
    /// Construct a `StreamRef` addressing the input's **best** stream of `kind`
    /// — the selector the legacy desugar uses.
    #[must_use]
    pub fn best(input_id: impl Into<String>, kind: StreamKind) -> Self {
        Self {
            input_id: input_id.into(),
            kind,
            selector: StreamSelector::Best,
        }
    }
}

/// One **video** crosspoint: a layout `cell` ← a video [`StreamRef`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct VideoCrosspoint {
    /// The destination layout cell id (`cells[].id`).
    pub cell: String,
    /// The source elementary stream feeding the cell.
    pub source: StreamRef,
}

/// One **audio** crosspoint: a program-bus channel or named discrete track
/// ← an audio [`StreamRef`].
///
/// The [`target`](AudioCrosspoint::target) names either the mixed program bus
/// ([`crate::PROGRAM_TRACK`], `"prog"`) or a named discrete output track — the
/// **same** track universe the [`crate::AudioRouting`] block (ADR-R005) declares.
/// This crosspoint composes with that block (it is the per-stream view of the
/// same routing), it does not introduce a second, conflicting audio model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AudioCrosspoint {
    /// The destination: a program-bus channel name or a named discrete track.
    pub target: String,
    /// The source elementary stream feeding the target.
    pub source: StreamRef,
    /// Program-bus contribution gain in dB (a level, not a rate; `0.0` ⇒ unity).
    /// Mirrors [`crate::AudioRoute::gain_db`]; defaults to unity.
    #[serde(default)]
    pub gain_db: f32,
    /// Whether the source contributes silence (still routed). Mirrors
    /// [`crate::AudioRoute::mute`].
    #[serde(default)]
    pub mute: bool,
}

/// One **subtitle** crosspoint: an overlay/caption `layer` ← a subtitle
/// [`StreamRef`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SubtitleCrosspoint {
    /// The destination subtitle layer id (an overlay id, today).
    pub layer: String,
    /// The source elementary stream feeding the layer.
    pub source: StreamRef,
}

/// Output rendition tap; a configured preview output must never carry PGM.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputBus {
    /// Post-switcher on-air canvas.
    #[default]
    Program,
    /// Pre-DSK clean feed; same canvas as PGM until DSK exists.
    Clean,
    /// Preview canvas of the declared M/E.
    Preview,
}

/// One **output** crosspoint: an `output` ← a `program` and bus tap.
///
/// The `program` defaults to [`MAIN_PROGRAM`] (`"main"`) — the single-program
/// world today; ADR-0030's `ProgramSet` will make multiple programs addressable,
/// at which point a non-`"main"` program becomes meaningful.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct OutputCrosspoint {
    /// The destination output, addressed by its stable [`crate::Output::id`]
    /// (the explicit operator id, or the derived label for a v1/v2 output that
    /// declares none — ADR-0034 / RT-12).
    pub output: String,
    /// The program this output carries. Absent ⇒ [`MAIN_PROGRAM`].
    #[serde(default = "main_program")]
    pub program: String,
    /// The actual canvas this output carries. Defaults to on-air PGM. Kept as an
    /// alias of [`OutputCrosspoint::video`] (ADR-0108 §6.1): `bus = "preview"`
    /// means `video = { bus = "preview" }`; when both are present they must agree.
    #[serde(default, skip_serializing_if = "is_program_bus")]
    pub bus: OutputBus,
    /// The output's video feed (ADR-0108). Absent ⇒ the `bus` alias, which
    /// itself defaults to Program: exactly today's behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<VideoFeed>,
    /// The output's audio feed (ADR-0108 §5). Absent ⇒ `follow`.
    #[serde(default, skip_serializing_if = "AudioFeed::is_follow")]
    pub audio: AudioFeed,
}

/// A named layout input before geometry, scaling, loss slate and overlays.
/// The source is resolved from a particular layout revision, never supplied
/// by the caller and never part of the logical address.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CellFeed {
    /// Stored layout identity, not the template name or display label.
    pub layout: String,
    /// Stable cell ID within that instance (not its ordinal).
    pub cell: String,
}

impl CellFeed {
    /// Canonical local pre-placement video address.
    #[must_use]
    pub fn into_video_bus(self) -> multiview_core::fabric::Bus {
        use multiview_core::fabric::{Bus, Plane, Producer};
        Bus::local(
            Producer::Cell {
                layout: self.layout,
                cell: self.cell,
            },
            Plane::Video,
        )
    }

    /// Internal bus label. Length-prefix the first UTF-8 string in bytes so
    /// colons and arbitrary Unicode in either ID are unambiguous.
    #[must_use]
    pub fn picture_bus(&self) -> String {
        format!("cell:{}:{}{}", self.layout.len(), self.layout, self.cell)
    }

    /// Accept only canonical, nonempty labels. Never cut through a code point.
    #[must_use]
    pub fn from_bus_name(name: &str) -> Option<Self> {
        let (size, pair) = name.strip_prefix("cell:")?.split_once(':')?;
        if size.starts_with('0') || !size.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (layout, cell) = pair.split_at_checked(size.parse().ok()?)?;
        if layout.trim().is_empty() || cell.trim().is_empty() {
            return None;
        }
        Some(Self {
            layout: layout.into(),
            cell: cell.into(),
        })
    }

    /// Resolve the pre-placement picture and Follow owner together. This
    /// deliberately does not use the wall's own audio or require its canvas
    /// to match the destination. Callers must still authorize the closure and
    /// check the selected input against the available sources.
    ///
    /// # Errors
    /// Returns a validation error for a different instance, invalid binding
    /// index, unknown cell, inline source or disconnected input.
    pub fn resolve<'a>(
        &self,
        instance: &str,
        doc: &'a crate::LayoutDocument,
    ) -> Result<&'a str, crate::ConfigError> {
        let unavailable = || crate::ConfigError::Validation("unavailable layout cell input".into());
        if self.layout != instance || instance.trim().is_empty() || self.cell.trim().is_empty() {
            return Err(unavailable());
        }
        doc.binding_index()?
            .get(self.cell.as_str())
            .copied()
            .flatten()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(unavailable)
    }
}

/// The video feed of an output (ADR-0108 §2.1). Externally tagged, never
/// untagged (ADR-0010): `{ bus = "program" }`, `{ source = "vt1" }`,
/// `{ layout = "NewsOne" }`, `{ cell = { layout = "NewsOne", cell = "left" } }`.
///
/// `Bus(Program)` follows the switcher (cuts and AUTO are seen as pictures);
/// `Source(id)` is that source directly and ignores the switcher. The two are
/// distinct routes even while Program happens to show the same source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum VideoFeed {
    /// A switcher bus of the one M/E: Program, Preview or Clean.
    Bus(OutputBus),
    /// Any configured source directly (cameras, media players, generators).
    Source(String),
    /// A stored layout (ADR-0108 slice 3): an aux canvas of its cells, taken
    /// live; resolved against the layouts library at take time.
    Layout(String),
    /// A layout's named input, following edits without rendering the wall.
    Cell(CellFeed),
}

impl VideoFeed {
    /// The Program bus feed (today's behaviour for every output).
    pub const PROGRAM: Self = Self::Bus(OutputBus::Program);

    /// The picture-bus name this feed reads: `program`, `preview`, `clean`,
    /// `src:<id>`, `aux:<layout>` or [`CellFeed::picture_bus`].
    #[must_use]
    pub fn picture_bus(&self) -> String {
        match self {
            Self::Bus(OutputBus::Program) => "program".to_owned(),
            Self::Bus(OutputBus::Preview) => "preview".to_owned(),
            Self::Bus(OutputBus::Clean) => "clean".to_owned(),
            Self::Source(id) => format!("src:{id}"),
            Self::Layout(id) => format!("aux:{id}"),
            Self::Cell(cell) => cell.picture_bus(),
        }
    }
}

/// The audio feed of an output (ADR-0108 §5.1). Externally tagged: a plain
/// string for `follow` / `program` / `none`, a table for `{ source = "x" }`
/// and `{ tracks = ["eng"] }`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AudioFeed {
    /// The audio that belongs to the video feed (the default).
    #[default]
    Follow,
    /// The mixed program bus.
    Program,
    /// Silence.
    None,
    /// One source's own audio.
    Source(String),
    /// Today's discrete-track selection.
    Tracks(Vec<String>),
}

impl AudioFeed {
    /// Whether this is the default `follow` (serde skip predicate).
    #[must_use]
    pub fn is_follow(&self) -> bool {
        *self == Self::Follow
    }
}

/// What `audio = "follow"` resolves to for a video feed (ADR-0108 §5.1).
///
/// Program and Clean carry the program mix; a source carries its own audio;
/// Preview carries the PVW source's audio, resolved at the tick (`None` here
/// means "the PVW source", which only the engine knows).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FollowAudio {
    /// The program mix.
    ProgramMix,
    /// This source's own audio.
    Source(String),
    /// The audio of whatever source the M/E's PVW currently selects.
    PreviewSource,
    /// A routed layout's audio: its stored `audio` attribute
    /// ([`crate::LayoutAudio`], the program mix by default; ADR-0108 §5.1),
    /// resolved from the layouts library, which this document does not hold.
    LayoutDefault,
    /// The cell's selected input, not the layout's default mix.
    Cell(CellFeed),
}

impl FollowAudio {
    /// Resolve `follow` for `video`.
    #[must_use]
    pub fn of(video: &VideoFeed) -> Self {
        match video {
            VideoFeed::Bus(OutputBus::Program | OutputBus::Clean) => Self::ProgramMix,
            VideoFeed::Bus(OutputBus::Preview) => Self::PreviewSource,
            VideoFeed::Source(id) => Self::Source(id.clone()),
            VideoFeed::Layout(_) => Self::LayoutDefault,
            VideoFeed::Cell(cell) => Self::Cell(cell.clone()),
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
// reason: serde's `skip_serializing_if` requires a `fn(&T) -> bool` predicate, so
// this cannot take `OutputBus` by value.
fn is_program_bus(bus: &OutputBus) -> bool {
    *bus == OutputBus::Program
}

impl OutputCrosspoint {
    /// View this crosspoint as a standalone [`OutputRef`] handle (the
    /// addressable `(output, program)` pair a runtime `RouteOutput` carries).
    #[must_use]
    pub fn as_ref(&self) -> OutputRef {
        OutputRef::new(self.output.clone(), self.program.clone())
    }

    /// The default crosspoint for `output`: Program, audio follow. This is what
    /// an output with no `[[routing.output]]` entry carries.
    #[must_use]
    pub fn program(output: impl Into<String>, program: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            program: program.into(),
            bus: OutputBus::Program,
            video: None,
            audio: AudioFeed::Follow,
        }
    }

    /// The effective video feed: `video` when present, else the `bus` alias.
    #[must_use]
    pub fn effective_video(&self) -> VideoFeed {
        self.video.clone().unwrap_or(VideoFeed::Bus(self.bus))
    }
}

/// The single-program default program name until ADR-0030's `ProgramSet` lands.
pub const MAIN_PROGRAM: &str = "main";

/// The default program name for serde (`#[serde(default)]` needs a free fn).
fn main_program() -> String {
    MAIN_PROGRAM.to_owned()
}

/// A reference to **one output's program** — `(output, program)` (ADR-0034 /
/// RT-12).
///
/// This is the TIER-2 → TIER-3 join the brief calls an *`OutputRef`*: it names
/// a configured output (by its stable [`crate::Output::id`]) and the program it
/// carries. The `program` defaults to [`MAIN_PROGRAM`] (`"main"`) — the
/// single-program world today; ADR-0030's `ProgramSet` will make multiple
/// programs addressable, at which point a non-`"main"` program becomes
/// meaningful.
///
/// It is the standalone, addressable sibling of [`OutputCrosspoint`] (which is a
/// row in the [`RoutingTable`]): an `OutputRef` is the handle a runtime
/// `RouteOutput` command (RT-11) carries. Like every routing union it is
/// **never untagged** (here, a plain two-field struct with `deny_unknown_fields`),
/// robust across the self-describing JSON wire form and non-self-describing TOML
/// (ADR-0010).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct OutputRef {
    /// The destination output's stable id ([`crate::Output::id`]).
    pub output: String,
    /// The program this output carries. Absent ⇒ [`MAIN_PROGRAM`].
    #[serde(default = "main_program")]
    pub program: String,
}

impl OutputRef {
    /// Construct an `OutputRef` for `output` carrying `program`.
    #[must_use]
    pub fn new(output: impl Into<String>, program: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            program: program.into(),
        }
    }

    /// Construct an `OutputRef` for `output` carrying the default
    /// [`MAIN_PROGRAM`] (`"main"`) — the single-program world until ADR-0030's
    /// `ProgramSet` lands.
    #[must_use]
    pub fn to_main(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            program: MAIN_PROGRAM.to_owned(),
        }
    }
}

/// The per-program **crosspoint table** (the `RouteMatrix` of the brief).
///
/// Four independently-keyed maps of crosspoints. An absent top-level `[routing]`
/// block desugars to an equivalent table; an explicit one is validated against
/// the document's declared cells / tracks / layers / outputs.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RoutingTable {
    /// Video crosspoints: cell ← video stream.
    #[serde(default)]
    pub video: Vec<VideoCrosspoint>,
    /// Audio crosspoints: bus channel / discrete track ← audio stream.
    #[serde(default)]
    pub audio: Vec<AudioCrosspoint>,
    /// Subtitle crosspoints: layer ← subtitle stream.
    #[serde(default)]
    pub subtitle: Vec<SubtitleCrosspoint>,
    /// Output crosspoints: output ← program.
    #[serde(default)]
    pub output: Vec<OutputCrosspoint>,
    /// Routed layouts composed at once (ADR-0108 §7 admission rule 1):
    /// `None` is the default ([`DEFAULT_MAX_AUX_CANVASES`]); `0` disables
    /// routed layouts. Bounded by [`MAX_AUX_CANVASES_LIMIT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_aux_canvases: Option<usize>,
    /// Distinct non-Program output rates run at once (#343, output-routing
    /// §12.6): each is one output clock thread. `None` is the default
    /// ([`DEFAULT_MAX_OUTPUT_CLOCKS`]); bounded by [`MAX_OUTPUT_CLOCKS_LIMIT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_clocks: Option<usize>,
}

/// Default `routing.max_aux_canvases` (ADR-0108 §7).
pub const DEFAULT_MAX_AUX_CANVASES: usize = 2;
/// The largest accepted `routing.max_aux_canvases`: every canvas is a CPU
/// compose on the one `routing-aux` thread, so the bound stays small.
pub const MAX_AUX_CANVASES_LIMIT: usize = 8;

/// Default `routing.max_output_clocks` (#343, §12.6).
pub const DEFAULT_MAX_OUTPUT_CLOCKS: usize = 2;
/// The largest accepted `routing.max_output_clocks`: every distinct output
/// rate is one clock thread plus its encoders.
pub const MAX_OUTPUT_CLOCKS_LIMIT: usize = 8;

impl RoutingTable {
    /// The effective `max_aux_canvases` (the default when unset).
    #[must_use]
    pub fn max_aux_canvases(&self) -> usize {
        self.max_aux_canvases.unwrap_or(DEFAULT_MAX_AUX_CANVASES)
    }

    /// The effective `max_output_clocks` (the default when unset).
    #[must_use]
    pub fn max_output_clocks(&self) -> usize {
        self.max_output_clocks.unwrap_or(DEFAULT_MAX_OUTPUT_CLOCKS)
    }

    /// Validate this table against the document's declared destinations and
    /// inputs.
    ///
    /// Enforces (structural references only — selector resolution is deferred to
    /// admission, so a [`StreamSelector::Language`]/[`StreamSelector::Index`]
    /// that does not resolve is **not** an error here):
    ///
    /// * every crosspoint's `source.input_id` resolves to a declared source;
    /// * every video crosspoint's `cell` resolves to a declared cell, and the
    ///   `source.kind` is [`StreamKind::Video`];
    /// * every audio crosspoint's `target` is a selectable track (the program
    ///   bus or a declared discrete track), and the `source.kind` is
    ///   [`StreamKind::Audio`], with a finite `gain_db`;
    /// * every subtitle crosspoint's `layer` resolves to a declared layer, and
    ///   the `source.kind` is [`StreamKind::Subtitle`];
    /// * every output crosspoint's `output` resolves to a declared output;
    /// * no cell / track / layer / output is bound by two crosspoints, and
    /// * `max_aux_canvases` is at most [`MAX_AUX_CANVASES_LIMIT`], and
    /// * `max_output_clocks` is at most [`MAX_OUTPUT_CLOCKS_LIMIT`].
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Validation`] naming the first violated invariant.
    pub fn validate(&self, refs: &RoutingRefs<'_>) -> Result<(), ConfigError> {
        if self
            .max_aux_canvases
            .is_some_and(|n| n > MAX_AUX_CANVASES_LIMIT)
        {
            return Err(ConfigError::Validation(format!(
                "routing.max_aux_canvases must be at most {MAX_AUX_CANVASES_LIMIT}"
            )));
        }
        if self
            .max_output_clocks
            .is_some_and(|n| n > MAX_OUTPUT_CLOCKS_LIMIT)
        {
            return Err(ConfigError::Validation(format!(
                "routing.max_output_clocks must be at most {MAX_OUTPUT_CLOCKS_LIMIT}"
            )));
        }
        self.validate_video(refs)?;
        self.validate_audio(refs)?;
        self.validate_subtitle(refs)?;
        self.validate_output(refs)?;
        Ok(())
    }

    fn validate_source(refs: &RoutingRefs<'_>, source: &StreamRef) -> Result<(), ConfigError> {
        if !refs.sources.contains(source.input_id.as_str()) {
            return Err(ConfigError::Validation(format!(
                "routing crosspoint binds unknown source input_id {:?}",
                source.input_id
            )));
        }
        Ok(())
    }

    fn validate_video(&self, refs: &RoutingRefs<'_>) -> Result<(), ConfigError> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.video.len());
        for xp in &self.video {
            Self::validate_source(refs, &xp.source)?;
            if xp.source.kind != StreamKind::Video {
                return Err(ConfigError::Validation(format!(
                    "video crosspoint for cell {:?} sources a non-video stream ({:?})",
                    xp.cell, xp.source.kind
                )));
            }
            if !refs.cells.contains(xp.cell.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "video crosspoint binds unknown cell {:?}",
                    xp.cell
                )));
            }
            if !seen.insert(xp.cell.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "two video crosspoints bind the same cell {:?}",
                    xp.cell
                )));
            }
        }
        Ok(())
    }

    fn validate_audio(&self, refs: &RoutingRefs<'_>) -> Result<(), ConfigError> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.audio.len());
        for xp in &self.audio {
            Self::validate_source(refs, &xp.source)?;
            if xp.source.kind != StreamKind::Audio {
                return Err(ConfigError::Validation(format!(
                    "audio crosspoint for target {:?} sources a non-audio stream ({:?})",
                    xp.target, xp.source.kind
                )));
            }
            if !xp.gain_db.is_finite() {
                return Err(ConfigError::Validation(format!(
                    "audio crosspoint for target {:?}: gain_db must be finite (got {})",
                    xp.target, xp.gain_db
                )));
            }
            if !refs.tracks.contains(xp.target.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "audio crosspoint binds unknown track/bus target {:?}",
                    xp.target
                )));
            }
            if !seen.insert(xp.target.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "two audio crosspoints bind the same target {:?}",
                    xp.target
                )));
            }
        }
        Ok(())
    }

    fn validate_subtitle(&self, refs: &RoutingRefs<'_>) -> Result<(), ConfigError> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.subtitle.len());
        for xp in &self.subtitle {
            Self::validate_source(refs, &xp.source)?;
            if xp.source.kind != StreamKind::Subtitle {
                return Err(ConfigError::Validation(format!(
                    "subtitle crosspoint for layer {:?} sources a non-subtitle stream ({:?})",
                    xp.layer, xp.source.kind
                )));
            }
            if !refs.layers.contains(xp.layer.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "subtitle crosspoint binds unknown layer {:?}",
                    xp.layer
                )));
            }
            if !seen.insert(xp.layer.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "two subtitle crosspoints bind the same layer {:?}",
                    xp.layer
                )));
            }
        }
        Ok(())
    }

    fn validate_output(&self, refs: &RoutingRefs<'_>) -> Result<(), ConfigError> {
        let mut seen: HashSet<&str> = HashSet::with_capacity(self.output.len());
        for xp in &self.output {
            if xp.program.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "output crosspoint for {:?} has an empty program",
                    xp.output
                )));
            }
            if !refs.outputs.contains(xp.output.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "output crosspoint binds unknown output {:?}",
                    xp.output
                )));
            }
            if !seen.insert(xp.output.as_str()) {
                return Err(ConfigError::Validation(format!(
                    "two output crosspoints bind the same output {:?}",
                    xp.output
                )));
            }
        }
        Ok(())
    }
}

/// The document-derived **reference universe** a [`RoutingTable`] validates
/// against: the declared source ids, cell ids, selectable audio tracks,
/// subtitle layer ids, and output labels. Borrowed so validation allocates no
/// owned copies of the id strings.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RoutingRefs<'a> {
    /// Declared source ids (`sources[].id`).
    pub sources: HashSet<&'a str>,
    /// Declared cell ids (`cells[].id`).
    pub cells: HashSet<&'a str>,
    /// Selectable audio tracks (program bus + named discrete tracks).
    pub tracks: HashSet<&'a str>,
    /// Declared subtitle layer ids (overlay ids today).
    pub layers: HashSet<&'a str>,
    /// Declared output ids ([`crate::Output::id`] — explicit operator id, or the
    /// derived label).
    pub outputs: HashSet<&'a str>,
}
