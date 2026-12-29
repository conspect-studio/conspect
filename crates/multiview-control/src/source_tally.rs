//! Per-source tally for contributors (#1070): is MY source on programme, on
//! preview, or not used, and is it heard?
//!
//! The state is **derived from what the engine actually drew and mixes**,
//! never from bindings, operator labels or external tally buses. Each
//! composite records the source pictures it placed (`CompositedFrame::drawn`:
//! a cell's own frame at non-zero opacity, the incoming picture of an AUTO
//! from its first contributing frame, the stinger clip while drawn, keyers at
//! a non-zero weight) and the ones selected with a weight but missing (a
//! slate). The clock keeps the last [`crate::state::DRAWN_HISTORY`] changes;
//! the sampler unions every set since its last read, so a one-frame
//! appearance is not missed.
//!
//! Rules (design note `docs/architecture/source-tally.md`):
//!
//! * **On programme** — the source's own picture was drawn on programme
//!   `main` since the last sample, or a routed output's on-air feed is that
//!   source directly (or a cell input bound to it). Monitor feeds (stored
//!   layouts, the preview bus) are not programme. Held for at least
//!   [`HOLD`] so a person can see a short appearance. A fully covered cell
//!   still counts (we do not prove occlusion).
//! * **On preview** — on the M/E's PVW tally (the PVW source, or a keyer going
//!   on with the next take), or the pending target of a routed output's take.
//! * **Not used** — neither, and nothing was missed.
//! * **Unknown** — whenever we cannot be sure: the engine (composites or the
//!   switcher's applied tick) has not advanced for [`STALE_AFTER`]; the
//!   source is not on this run; its signal is lost (`NoSignal` /
//!   `Reconnecting`); it is selected but its picture is not there (a slate);
//!   or the sampler fell behind the drawn history (a gap) and cannot say it
//!   was not used. Never a stale "on programme".
//! * **Audible** — its sound is in programme `main`'s mix (with an M/E: the
//!   PGM source, or the incoming source during a fade, with a route into the
//!   programme bus), or a routed output carries it directly (`src:<id>`,
//!   `track:<name>` through the route's input, `preview` through the PVW
//!   source). Held for [`HOLD`], which also covers a crossfade's tail.
//!   A return output (mix-minus) carries the programme minus its exclusions,
//!   so it adds no one who is not already audible in programme.
//!
//! Media-player aliases resolve both ways: a source of kind `media_player`
//! and its player id name the same picture and sound.
//!
//! Everything here runs on the control plane: the sampler reads wait-free
//! latest-state slots and never touches the output clock.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use multiview_core::traits::SourceState;
use serde::{Deserialize, Serialize};

/// An engine that has not composed a new frame (or, with an M/E, applied a
/// switcher tick) for this long is not trusted: the tally reads `unknown`.
pub const STALE_AFTER: Duration = Duration::from_millis(500);

/// The minimum time `on_programme` (and `audible`) is shown after the
/// source was last drawn (heard), so a short appearance is seen.
pub const HOLD: Duration = Duration::from_secs(1);

/// The programme name of the one engine programme.
pub const MAIN: &str = "main";

/// A contributor's tally state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SourceTallyState {
    /// Its picture is on a programme or routed output now (or was within
    /// the hold time).
    OnProgramme,
    /// On a preview bus or the pending target of a take.
    OnPreview,
    /// Neither, and nothing was missed.
    NotUsed,
    /// Not certain: stale readback, lost signal, a slate in its place, a
    /// sampling gap, or the session authority is unavailable.
    Unknown,
}

/// One source's tally, as the stream delivers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SourceTally {
    /// The source id (echoed so a client can assert it).
    pub source_id: String,
    /// The state.
    pub state: SourceTallyState,
    /// Heard in programme `main`'s mix (or a routed output's own audio);
    /// always `false` when `state` is `unknown`.
    pub audible: bool,
    /// The programmes / outputs carrying its picture (`main`, `output:<id>`),
    /// names only; empty unless `on_programme`.
    pub programmes: Vec<String>,
}

impl SourceTally {
    /// The unknown tally of `source_id`.
    #[must_use]
    pub fn unknown(source_id: &str) -> Self {
        Self {
            source_id: source_id.to_owned(),
            state: SourceTallyState::Unknown,
            audible: false,
            programmes: Vec::new(),
        }
    }
}

/// The M/E's state the tally needs, resolved to source ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MeTally {
    /// Sources on PVW and keyers going on next.
    pub preview: BTreeSet<String>,
    /// The PVW source (an output carrying `preview` audio carries it).
    pub preview_source: String,
    /// The PGM source (background), whose audio the programme carries.
    pub program_source: String,
    /// The incoming source while an AUTO is in flight (its audio ramps in).
    pub incoming: Option<String>,
}

/// One routed output's on-air picture and audio, resolved to source ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutedOutput {
    /// The source its on-air feed shows directly (a source or a cell input);
    /// programme, clean, preview and stored-layout feeds show none.
    pub showing: BTreeSet<String>,
    /// Sources the pending take would show directly.
    pub pending: BTreeSet<String>,
    /// Sources whose audio the output carries directly (and, during an
    /// audio change, the outgoing one).
    pub audio: BTreeSet<String>,
    /// Sources the output may be showing, unprovably: the cells of a stored
    /// layout on air (or pending) on it. No per-cell drawn readback exists
    /// for a routed layout and the engine reports lifecycle for the
    /// programme canvas only, so they read `unknown`, never `not_used`.
    pub uncertain: BTreeSet<String>,
    /// Stored layouts on air (or pending) on it whose cells cannot be read
    /// (layout id -> reason slug, see [`StoredCells`]). Any source could be
    /// on one, so every source not on programme reads `unknown`.
    pub unreadable: BTreeMap<String, &'static str>,
}

/// Everything the derivation reads, sampled off the clock.
#[derive(Debug, Clone, Default)]
pub struct TallyInputs {
    /// When the engine was last seen advancing (`None`: never).
    pub engine_seen: Option<Instant>,
    /// The programme canvas's cell sources and their lifecycle.
    pub canvas: HashMap<String, SourceState>,
    /// Pictures drawn on programme `main` since the last sample (keyers
    /// resolved to their fill and key ids).
    pub drawn: BTreeSet<String>,
    /// Selected with a weight on `main` since the last sample, but their
    /// picture was not there.
    pub missing: BTreeSet<String>,
    /// The sampler missed some drawn sets.
    pub gap: bool,
    /// The M/E, when one runs.
    pub me: Option<MeTally>,
    /// Routed outputs by config id.
    pub outputs: BTreeMap<String, RoutedOutput>,
    /// Source ids whose route contributes to the programme bus.
    pub program_audio: BTreeSet<String>,
    /// Media-player aliases: source id -> player id.
    pub aliases: BTreeMap<String, String>,
    /// Every source id of this run.
    pub known: BTreeSet<String>,
}

impl TallyInputs {
    /// The one name of a picture: a media-player source's player id.
    fn canon<'a>(&'a self, id: &'a str) -> &'a str {
        self.aliases.get(id).map_or(id, String::as_str)
    }

    /// Whether `set` names `id`'s picture under any alias.
    fn has(&self, set: &BTreeSet<String>, id: &str) -> bool {
        let want = self.canon(id);
        set.iter().any(|s| self.canon(s) == want)
    }

    fn is(&self, a: &str, b: &str) -> bool {
        self.canon(a) == self.canon(b)
    }
}

/// Derive `source_id`'s tally at `now` (no hold: see [`SourceTallyBoard`]).
#[must_use]
pub fn derive(inputs: &TallyInputs, source_id: &str, now: Instant) -> SourceTally {
    let fresh = inputs
        .engine_seen
        .is_some_and(|seen| now.saturating_duration_since(seen) <= STALE_AFTER);
    if !fresh || !inputs.known.contains(source_id) {
        return SourceTally::unknown(source_id);
    }
    let lost = inputs.canvas.iter().any(|(id, s)| {
        inputs.is(id, source_id) && matches!(s, SourceState::NoSignal | SourceState::Reconnecting)
    });
    let on_main = inputs.has(&inputs.drawn, source_id);
    if lost || (!on_main && inputs.has(&inputs.missing, source_id)) {
        return SourceTally::unknown(source_id);
    }
    // An unreadable layout on any output could bind any source.
    let uncertain = inputs
        .outputs
        .values()
        .any(|o| !o.unreadable.is_empty() || inputs.has(&o.uncertain, source_id));
    let mut programmes = Vec::new();
    if on_main {
        programmes.push(MAIN.to_owned());
    }
    for (id, output) in &inputs.outputs {
        if inputs.has(&output.showing, source_id) {
            programmes.push(format!("output:{id}"));
        }
    }
    let on_preview = inputs
        .me
        .as_ref()
        .is_some_and(|me| inputs.has(&me.preview, source_id))
        || inputs
            .outputs
            .values()
            .any(|o| inputs.has(&o.pending, source_id));
    let state = if !programmes.is_empty() {
        SourceTallyState::OnProgramme
    } else if inputs.gap || uncertain {
        // It may have been drawn in a set we never read.
        return SourceTally::unknown(source_id);
    } else if on_preview {
        SourceTallyState::OnPreview
    } else {
        SourceTallyState::NotUsed
    };
    let routed = inputs.has(&inputs.program_audio, source_id);
    let in_mix = match &inputs.me {
        Some(me) => {
            routed
                && (inputs.is(&me.program_source, source_id)
                    || me
                        .incoming
                        .as_deref()
                        .is_some_and(|i| inputs.is(i, source_id)))
        }
        None => routed,
    };
    let direct = inputs
        .outputs
        .values()
        .any(|o| inputs.has(&o.audio, source_id));
    SourceTally {
        source_id: source_id.to_owned(),
        state,
        audible: in_mix || direct,
        programmes,
    }
}

/// What the board remembers of a source to hold it.
#[derive(Debug, Clone, Default)]
struct Held {
    programme: Option<(Instant, Vec<String>)>,
    audible: Option<Instant>,
}

/// Open tally streams, per holder (oldest first) and in total.
#[derive(Debug, Default)]
struct Streams {
    total: usize,
    next: u64,
    by_holder: HashMap<String, Vec<OpenStream>>,
}

/// One open stream as the limiter tracks it.
#[derive(Debug)]
struct OpenStream {
    id: u64,
    source: String,
    opened: Instant,
    replaced: Arc<tokio::sync::Notify>,
}

/// At most this many open tally streams per holder (a contributor session
/// token or a control-plane key)...
pub const STREAMS_PER_HOLDER: usize = 4;
/// ...and in total on this node; more are refused with 429.
pub const STREAMS_TOTAL: usize = 512;
/// A stream younger than this is never replaced (the newer one gets 429):
/// clients that reconnect on `ended {"reason":"replaced"}` against the
/// contract cannot evict each other faster than this.
pub const REPLACE_MIN_AGE: Duration = Duration::from_secs(10);

/// The latest tally of every known source, published by the sampler and read
/// by streams: wait-free for readers, replaced only on change.
#[derive(Debug)]
pub struct SourceTallyBoard {
    tx: tokio::sync::watch::Sender<Arc<BTreeMap<String, SourceTally>>>,
    held: Mutex<HashMap<String, Held>>,
    streams: Arc<Mutex<Streams>>,
    replace_min_age: Duration,
}

impl Default for SourceTallyBoard {
    fn default() -> Self {
        Self::new()
    }
}

/// One open stream's slot; released on drop, or when a newer stream of the
/// same holder for the same source replaces it.
#[derive(Debug)]
pub struct StreamSlot {
    streams: Arc<Mutex<Streams>>,
    holder: String,
    id: u64,
    replaced: Arc<tokio::sync::Notify>,
}

impl StreamSlot {
    /// Resolves once a newer stream replaced this one (its slot is already
    /// released): the stream ends.
    pub async fn replaced(&self) {
        self.replaced.notified().await;
    }
}

impl Streams {
    /// Release stream `id` of `holder`; whether it was still counted.
    fn release(&mut self, holder: &str, id: u64) -> Option<OpenStream> {
        let mine = self.by_holder.get_mut(holder)?;
        let at = mine.iter().position(|s| s.id == id)?;
        let gone = mine.remove(at);
        if mine.is_empty() {
            self.by_holder.remove(holder);
        }
        self.total = self.total.saturating_sub(1);
        Some(gone)
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        let mut streams = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = streams.release(&self.holder, self.id);
    }
}

impl SourceTallyBoard {
    /// An empty board (every source reads `unknown`).
    #[must_use]
    pub fn new() -> Self {
        let (tx, _) = tokio::sync::watch::channel(Arc::new(BTreeMap::new()));
        Self {
            tx,
            held: Mutex::new(HashMap::new()),
            streams: Arc::new(Mutex::new(Streams::default())),
            replace_min_age: REPLACE_MIN_AGE,
        }
    }

    /// The board with another minimum age before a stream can be replaced
    /// (default [`REPLACE_MIN_AGE`]); for tests that cannot wait 10 s.
    #[must_use]
    pub fn with_replace_min_age(mut self, age: Duration) -> Self {
        self.replace_min_age = age;
        self
    }

    /// Open a stream slot for `holder` on `source` at `now`, or `None` when
    /// it or the node is at its limit. A holder at its limit that already
    /// streams `source` replaces its oldest such stream (a reconnecting
    /// client whose old connection has not closed yet), which ends; but
    /// only one at least [`REPLACE_MIN_AGE`] old (the board's setting),
    /// else `None`.
    #[must_use]
    pub fn open_stream(&self, holder: &str, source: &str, now: Instant) -> Option<StreamSlot> {
        let mut streams = self
            .streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mine = streams.by_holder.get(holder).map_or(0, Vec::len);
        if mine >= STREAMS_PER_HOLDER {
            let oldest = streams
                .by_holder
                .get(holder)
                .and_then(|m| m.iter().find(|s| s.source == source))
                .filter(|s| now.saturating_duration_since(s.opened) >= self.replace_min_age)
                .map(|s| s.id)?;
            if let Some(gone) = streams.release(holder, oldest) {
                gone.replaced.notify_one();
            }
        } else if streams.total >= STREAMS_TOTAL {
            return None;
        }
        let id = streams.next;
        streams.next = streams.next.wrapping_add(1);
        streams.total = streams.total.saturating_add(1);
        let replaced = Arc::new(tokio::sync::Notify::new());
        streams
            .by_holder
            .entry(holder.to_owned())
            .or_default()
            .push(OpenStream {
                id,
                source: source.to_owned(),
                opened: now,
                replaced: Arc::clone(&replaced),
            });
        Some(StreamSlot {
            streams: Arc::clone(&self.streams),
            holder: holder.to_owned(),
            id,
            replaced,
        })
    }

    /// Open streams on this node now.
    #[must_use]
    pub fn open_streams(&self) -> usize {
        self.streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .total
    }

    /// Publish `inputs` at `now`, applying [`HOLD`]; notifies subscribers
    /// only when a tally changed. Returns the sources whose tally changed.
    #[must_use = "the changed tallies; ignore with `let _` when only publishing"]
    pub fn publish(&self, inputs: &TallyInputs, now: Instant) -> Vec<SourceTally> {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        held.retain(|id, _| inputs.known.contains(id));
        let next: BTreeMap<String, SourceTally> = inputs
            .known
            .iter()
            .map(|id| {
                let mut tally = derive(inputs, id, now);
                let memory = held.entry(id.clone()).or_default();
                hold(&mut tally, memory, now);
                (id.clone(), tally)
            })
            .collect();
        drop(held);
        let mut changed = Vec::new();
        self.tx.send_if_modified(|current| {
            for (id, tally) in &next {
                if current.get(id) != Some(tally) {
                    changed.push(tally.clone());
                }
            }
            for id in current.keys() {
                if !next.contains_key(id) {
                    changed.push(SourceTally::unknown(id));
                }
            }
            if changed.is_empty() {
                false
            } else {
                *current = Arc::new(next);
                true
            }
        });
        changed
    }

    /// `source_id`'s current tally (`unknown` when not on the board).
    #[must_use]
    pub fn get(&self, source_id: &str) -> SourceTally {
        self.tx
            .borrow()
            .get(source_id)
            .cloned()
            .unwrap_or_else(|| SourceTally::unknown(source_id))
    }

    /// A change subscription.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Arc<BTreeMap<String, SourceTally>>> {
        self.tx.subscribe()
    }
}

/// Keep `on_programme` and `audible` up for [`HOLD`] after they were last
/// true. `unknown` is never held over: uncertainty wins at once.
fn hold(tally: &mut SourceTally, memory: &mut Held, now: Instant) {
    if tally.state == SourceTallyState::Unknown {
        *memory = Held::default();
        return;
    }
    if tally.state == SourceTallyState::OnProgramme {
        memory.programme = Some((now, tally.programmes.clone()));
    } else if let Some((at, programmes)) = &memory.programme {
        if now.saturating_duration_since(*at) < HOLD {
            tally.state = SourceTallyState::OnProgramme;
            tally.programmes.clone_from(programmes);
        } else {
            memory.programme = None;
        }
    }
    if tally.audible {
        memory.audible = Some(now);
    } else if let Some(at) = memory.audible {
        if now.saturating_duration_since(at) < HOLD {
            tally.audible = true;
        } else {
            memory.audible = None;
        }
    }
}

/// Resolve the M/E's preview tally and buses to source ids (keyer roles
/// through the published keyer definitions).
#[must_use]
pub fn me_tally(
    snapshot: &multiview_engine::switcher_control::SwitcherSnapshot,
    defs: Option<&multiview_engine::keyer::KeyerDefinitions>,
) -> MeTally {
    use multiview_engine::keyer::{TallyRole, TallySet};
    let resolve = |set: &TallySet| -> BTreeSet<String> {
        set.roles()
            .filter_map(|role| match role {
                TallyRole::Program => Some(snapshot.program.as_str().to_owned()),
                TallyRole::Preview => Some(snapshot.preview.as_str().to_owned()),
                TallyRole::Fill(k) | TallyRole::Key(k) => defs
                    .and_then(|d| d.defs.get(usize::from(k)))
                    .and_then(Option::as_ref)
                    .and_then(|d| match role {
                        TallyRole::Fill(_) => Some(d.fill_id.to_string()),
                        _ => d.key_id.as_deref().map(str::to_owned),
                    }),
            })
            .collect()
    };
    // Its audio ramps in over the whole flight (ADR-0104 §4).
    let incoming = snapshot
        .in_flight
        .then(|| snapshot.preview.as_str().to_owned());
    MeTally {
        preview: resolve(&snapshot.tally.preview),
        preview_source: snapshot.preview.as_str().to_owned(),
        program_source: snapshot.program.as_str().to_owned(),
        incoming,
    }
}

/// The source a routed feed shows directly. Programme and clean show what
/// `main` shows; the preview bus is a monitor; a stored layout's cells are
/// [`layout_cells`].
fn feed_source(feed: &crate::output_routing::RoutedFeed) -> Option<String> {
    use crate::output_routing::RoutedFeed;
    match feed {
        RoutedFeed::Source(id) => Some(id.clone()),
        RoutedFeed::Cell(binding) => Some(binding.input.clone()),
        RoutedFeed::Program | RoutedFeed::Clean | RoutedFeed::Preview | RoutedFeed::Layout(_) => {
            None
        }
    }
}

/// The source an output audio label carries directly (`None`: the programme
/// mix, silence, or an unresolvable label).
fn audio_source(
    label: &str,
    me: Option<&MeTally>,
    tracks: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(id) = label.strip_prefix("src:") {
        return Some(id.to_owned());
    }
    if let Some(name) = label.strip_prefix("track:") {
        return tracks.get(name).cloned();
    }
    if label == "preview" {
        return me.map(|m| m.preview_source.clone());
    }
    None
}

/// A stored layout's bound sources, as far as they can be proven.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredCells {
    /// The sources its cells bind.
    Known(Vec<String>),
    /// Its cells cannot be read now (the slug says why): any source could
    /// be on it.
    Unreadable(&'static str),
}

/// [`StoredCells::Unreadable`]: the library could not be read (load failed,
/// store busy, or a store that cannot prove a cached copy current).
pub const LIBRARY_UNAVAILABLE: &str = "library-unavailable";
/// [`StoredCells::Unreadable`]: the library changed and its new revision is
/// still loading off the sampler.
pub const LIBRARY_LOADING: &str = "library-loading";
/// [`StoredCells::Unreadable`]: the layout's body does not parse.
pub const BODY_UNPARSEABLE: &str = "body-unparseable";
/// [`StoredCells::Unreadable`]: no such layout in the library, and none
/// landed on the output.
pub const NOT_IN_LIBRARY: &str = "not-in-library";

/// The sources bound by stored layout `id` on an output: from the layout
/// that has landed on it (or is pending) when it is that layout, else from
/// the library (`stored`).
fn layout_cells(
    id: &str,
    landed: [Option<&crate::output_routing::LayoutBody>; 2],
    stored: &dyn Fn(&str) -> StoredCells,
) -> StoredCells {
    landed
        .into_iter()
        .flatten()
        .find(|body| body.0.id == id)
        .map_or_else(
            || stored(id),
            |body| {
                StoredCells::Known(
                    body.0
                        .layout
                        .cells
                        .iter()
                        .filter_map(|cell| cell.source.clone())
                        .collect(),
                )
            },
        )
}

/// Resolve each routed output's live and pending feeds and its audio.
/// `tracks` maps a discrete track name to its route's input id; `stored`
/// gives a library layout's bound sources (for a layout not yet landed).
/// A layout whose cells cannot be read goes into
/// [`RoutedOutput::unreadable`], never into an empty cell list.
///
/// Every output counts as a viewer output (programme): the routing
/// readback cannot tell a monitor output from one that goes to air. Only
/// the preview bus is a monitor feed.
#[must_use]
pub fn routed_outputs(
    live: &crate::output_routing::RoutingLive,
    me: Option<&MeTally>,
    tracks: &BTreeMap<String, String>,
    stored: &dyn Fn(&str) -> StoredCells,
) -> BTreeMap<String, RoutedOutput> {
    use crate::output_routing::RoutedFeed;
    live.outputs
        .iter()
        .map(|(id, o)| {
            let landed = [o.cells.layout.as_ref(), o.cells.pending_layout.as_ref()];
            let mut uncertain = BTreeSet::new();
            let mut unreadable = BTreeMap::new();
            for feed in [o.current_feed(), o.pending_feed()].into_iter().flatten() {
                if let RoutedFeed::Layout(layout) = feed {
                    match layout_cells(&layout, landed, stored) {
                        StoredCells::Known(cells) => uncertain.extend(cells),
                        StoredCells::Unreadable(reason) => {
                            unreadable.insert(layout, reason);
                        }
                    }
                }
            }
            let showing = o
                .current_feed()
                .as_ref()
                .and_then(feed_source)
                .into_iter()
                .collect();
            let pending = o
                .pending_feed()
                .as_ref()
                .and_then(feed_source)
                .into_iter()
                .collect();
            // Both ends of an audio change are heard while it lands: a
            // pending take's choice, and a staged fade's outgoing source
            // (`audio` already names its destination). A mix-minus return
            // output silenced for the very source `audio` names does not
            // carry it. The flag is one tick older than the label, so a flag
            // that names another source, or none, hides nothing: a source
            // fading in must never read unheard (#1070 follow-up).
            let silenced = o
                .audio_silenced
                .as_deref()
                .and_then(|reason| reason.strip_prefix("excluded:"));
            let carried = o
                .audio
                .as_deref()
                .and_then(|label| audio_source(label, me, tracks))
                .filter(|source| silenced != Some(source.as_str()));
            let audio = o
                .pending_audio
                .as_deref()
                .into_iter()
                .chain(o.audio_outgoing.iter().map(String::as_str))
                .filter_map(|label| audio_source(label, me, tracks))
                .chain(carried)
                .collect();
            (
                id.clone(),
                RoutedOutput {
                    showing,
                    pending,
                    audio,
                    uncertain,
                    unreadable,
                },
            )
        })
        .collect()
}

/// The sampler's period. With [`HOLD`], the worst-case delay from a picture
/// first drawn to the stream is one period plus one clock tick.
pub const SAMPLE_EVERY: Duration = Duration::from_millis(100);

/// What the sampler remembers between reads.
#[derive(Debug, Default)]
pub struct SamplerCursor {
    composed: Option<u64>,
    composed_seen: Option<Instant>,
    applied: Option<u64>,
    applied_seen: Option<Instant>,
    drawn: u64,
    library: LibraryCache,
}

/// Stored layout id -> its bound sources (`None`: the body does not parse).
type Library = HashMap<String, Option<Vec<String>>>;

/// What a cached [`Library`] was read at: the accepted snapshot (by
/// pointer), or the repository's [`crate::repository::Repository::revision`].
#[derive(Debug, Clone)]
enum LibraryRevision {
    Accepted(Arc<crate::boot_model::DesiredState>),
    Store(u64),
}

/// [`LibraryCache::failed`]'s revision for a failed accepted-snapshot load.
const ACCEPTED_FAILED: u64 = u64::MAX;

/// After a failed library load, the next one starts no sooner than this.
const LIBRARY_RETRY: Duration = Duration::from_secs(1);

/// The layout library as the sampler reads it: used only while provably
/// current, loaded from the repository off the sampler thread.
#[derive(Debug, Default)]
struct LibraryCache {
    ready: Option<(LibraryRevision, Arc<Library>)>,
    /// A repository load in flight, for this revision.
    loading: Option<(u64, std::sync::mpsc::Receiver<Result<Library, String>>)>,
    /// The last failed load: revision, when, and its error.
    failed: Option<(u64, Instant, String)>,
    /// Unreadable layouts already logged: (layout id, reason).
    logged: BTreeSet<(String, &'static str)>,
}

impl LibraryCache {
    /// The library, if it is provably current; else why not.
    fn current(
        &mut self,
        state: &crate::state::AppState,
        now: Instant,
    ) -> Result<Arc<Library>, &'static str> {
        if let Some(model) = &state.boot_model {
            // A failed snapshot load is disk I/O: not retried every sample.
            if self.failed.as_ref().is_some_and(|(at, when, _)| {
                *at == ACCEPTED_FAILED && now.saturating_duration_since(*when) < LIBRARY_RETRY
            }) {
                return Err(LIBRARY_UNAVAILABLE);
            }
            match model.accepted() {
                Ok(Some(desired)) => return Ok(self.accepted(desired)),
                // No accepted snapshot: the repository is the library.
                Ok(None) => {}
                Err(error) => {
                    self.log_failure(ACCEPTED_FAILED, now, error);
                    return Err(LIBRARY_UNAVAILABLE);
                }
            }
        }
        // A store that cannot prove a copy current is never cached, and
        // never queried on the sampler.
        let Some(revision) = state.repository.revision() else {
            return Err(LIBRARY_UNAVAILABLE);
        };
        self.poll(now);
        if let Some((LibraryRevision::Store(at), library)) = &self.ready {
            if *at == revision {
                return Ok(Arc::clone(library));
            }
        }
        if self.loading.is_some() {
            return Err(LIBRARY_LOADING);
        }
        if self.failed.as_ref().is_some_and(|(at, when, _)| {
            *at == revision && now.saturating_duration_since(*when) < LIBRARY_RETRY
        }) {
            return Err(LIBRARY_UNAVAILABLE);
        }
        self.start(state, revision);
        Err(LIBRARY_LOADING)
    }

    /// The library of an accepted snapshot, parsed once per snapshot.
    fn accepted(&mut self, desired: Arc<crate::boot_model::DesiredState>) -> Arc<Library> {
        if let Some((LibraryRevision::Accepted(at), library)) = &self.ready {
            if Arc::ptr_eq(at, &desired) {
                return Arc::clone(library);
            }
        }
        let library: Arc<Library> = Arc::new(
            desired
                .layouts
                .iter()
                .map(|l| {
                    (
                        l.id.clone(),
                        crate::routes::routing::layout_cell_sources(&l.body),
                    )
                })
                .collect(),
        );
        self.ready = Some((LibraryRevision::Accepted(desired), Arc::clone(&library)));
        self.failed = None;
        library
    }

    /// Collect a finished load.
    fn poll(&mut self, now: Instant) {
        let Some((revision, rx)) = &self.loading else {
            return;
        };
        let revision = *revision;
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("library loader ended without a result".to_owned())
            }
        };
        self.loading = None;
        match result {
            Ok(library) => {
                self.ready = Some((LibraryRevision::Store(revision), Arc::new(library)));
                self.failed = None;
            }
            Err(error) => self.log_failure(revision, now, error),
        }
    }

    /// Load revision `revision` of the repository on its own thread: a slow
    /// store never delays the sampler.
    fn start(&mut self, state: &crate::state::AppState, revision: u64) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let repository = Arc::clone(&state.repository);
        let spawned = std::thread::Builder::new()
            .name("tally-layout-library".into())
            .spawn(move || {
                let result = repository
                    .list_layouts()
                    .map(|layouts| {
                        layouts
                            .into_iter()
                            .map(|v| {
                                let cells =
                                    crate::routes::routing::layout_cell_sources(&v.layout.body);
                                (v.layout.id, cells)
                            })
                            .collect()
                    })
                    .map_err(|e| e.to_string());
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => self.loading = Some((revision, rx)),
            Err(error) => self.log_failure(revision, Instant::now(), error.to_string()),
        }
    }

    /// Record a failed load; logged once per distinct error.
    fn log_failure(&mut self, revision: u64, now: Instant, error: String) {
        if self
            .failed
            .as_ref()
            .is_none_or(|(_, _, last)| *last != error)
        {
            tracing::warn!(%error, "tally: the layout library cannot be read; layouts on outputs read unknown");
        }
        self.failed = Some((revision, now, error));
    }

    /// Log each unreadable layout once per reason, and its recovery.
    fn log_unreadable(&mut self, outputs: &BTreeMap<String, RoutedOutput>) {
        let now: BTreeSet<(String, &'static str)> = outputs
            .values()
            .flat_map(|o| o.unreadable.iter().map(|(id, r)| (id.clone(), *r)))
            .collect();
        for (layout, reason) in now.difference(&self.logged) {
            tracing::warn!(
                layout = %layout,
                reason = *reason,
                "tally: a stored layout on an output cannot be read; every source not on programme reads unknown"
            );
        }
        for (layout, reason) in self.logged.difference(&now) {
            tracing::info!(layout = %layout, reason = *reason, "tally: stored layout readable again");
        }
        self.logged = now;
    }
}

/// Sample the engine's published state into `board` every [`SAMPLE_EVERY`],
/// for ever. Reads only wait-free latest-state slots and stores; never awaits
/// the engine (invariant #10).
pub async fn run_sampler(state: crate::state::AppState, board: Arc<SourceTallyBoard>) {
    let mut interval = tokio::time::interval(SAMPLE_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut cursor = SamplerCursor::default();
    loop {
        interval.tick().await;
        let now = Instant::now();
        let inputs = sample(&state, &mut cursor, now);
        let _changed = board.publish(&inputs, now);
    }
}

/// One sample of `state` (see [`run_sampler`]). The engine is "seen" while
/// it composes new frames (a last-good repeat does not count) and, with an
/// M/E, while the switcher applies ticks.
#[must_use]
pub fn sample(
    state: &crate::state::AppState,
    cursor: &mut SamplerCursor,
    now: Instant,
) -> TallyInputs {
    let latest = state.engine.state.latest();
    let tick = latest.as_ref().and_then(|s| s.tick());
    if let Some(t) = tick {
        if cursor.composed != Some(t.composed_tick) {
            cursor.composed = Some(t.composed_tick);
            cursor.composed_seen = Some(now);
        }
    }
    let mut engine_seen = cursor.composed_seen;
    if let Some(control) = state.switcher.as_ref() {
        let applied = control.applied_tick();
        if cursor.applied != Some(applied) {
            cursor.applied = Some(applied);
            cursor.applied_seen = Some(now);
        }
        engine_seen = engine_seen.min(cursor.applied_seen);
    }
    let defs = state
        .switcher
        .as_ref()
        .and_then(multiview_engine::switcher_control::SwitcherControl::keyer_definitions);
    let me = state.switcher.as_ref().and_then(|control| {
        let snapshot = control.snapshot()?;
        Some(me_tally(&snapshot, defs.as_deref()))
    });
    let (mut drawn, mut missing, mut gap) = (BTreeSet::new(), BTreeSet::new(), false);
    if let Some(t) = tick {
        let (sets, lost) = t.drawn.since(cursor.drawn);
        gap = lost;
        // The current set is on air now even when it did not change.
        let current = t.drawn.current().into_iter();
        for set in sets.into_iter().chain(current) {
            drawn.extend(set.sources.iter().cloned());
            missing.extend(set.missing.iter().cloned());
            for (k, def) in defs.iter().flat_map(|d| d.defs.iter().enumerate()) {
                let (Some(def), Ok(k)) = (def, u8::try_from(k)) else {
                    continue;
                };
                // Drawn, or engaged at a weight with no picture to draw
                // (its sources are selected but missing).
                let target = if set.keyer(k) {
                    &mut drawn
                } else if set.keyer_missing(k) {
                    &mut missing
                } else {
                    continue;
                };
                target.insert(def.fill_id.to_string());
                if let Some(key) = &def.key_id {
                    target.insert(key.to_string());
                }
            }
        }
        cursor.drawn = t.drawn.changes;
    }
    let mut canvas = tick.map(|t| t.sources.as_ref().clone()).unwrap_or_default();
    if let Some(current) = tick.and_then(|t| t.drawn.current()) {
        mark_lost_keyers(&mut canvas, current, defs.as_deref());
    }
    let routing = state.audio_routing.snapshot().0;
    let routes = routing
        .as_ref()
        .map(|r| r.routes.as_slice())
        .unwrap_or_default();
    let program_audio = routes
        .iter()
        .filter(|r| r.contributes_to_program())
        .map(|r| r.input_id.clone())
        .collect();
    let tracks = routes
        .iter()
        .filter_map(|r| Some((r.target_track.clone()?, r.input_id.clone())))
        .collect();
    let outputs = sample_outputs(state, &mut cursor.library, me.as_ref(), &tracks, now);
    let sources = crate::routes::sources::accepted_sources_system(state);
    let aliases = sources
        .iter()
        .filter_map(|source| match &source.kind {
            multiview_config::SourceKind::MediaPlayer { player } => {
                Some((source.id.clone(), player.clone()))
            }
            _ => None,
        })
        .collect();
    let known = sources.into_iter().map(|source| source.id).collect();
    TallyInputs {
        engine_seen,
        canvas,
        drawn,
        missing,
        gap,
        me,
        outputs,
        program_audio,
        aliases,
        known,
    }
}

/// The routed outputs as [`routed_outputs`] reads them, the layout library
/// read only when a stored layout needs it, and only while provably current
/// (see [`LibraryCache`]).
fn sample_outputs(
    state: &crate::state::AppState,
    cache: &mut LibraryCache,
    me: Option<&MeTally>,
    tracks: &BTreeMap<String, String>,
    now: Instant,
) -> BTreeMap<String, RoutedOutput> {
    let Some(live) = state
        .output_routing
        .as_ref()
        .and_then(|control| control.routing.snapshot())
    else {
        cache.logged.clear();
        return BTreeMap::new();
    };
    let outputs = {
        let library = std::cell::OnceCell::new();
        let cache_cell = std::cell::RefCell::new(&mut *cache);
        let stored = |id: &str| {
            let library = library.get_or_init(|| cache_cell.borrow_mut().current(state, now));
            match library {
                Err(reason) => StoredCells::Unreadable(reason),
                Ok(library) => match library.get(id) {
                    Some(Some(cells)) => StoredCells::Known(cells.clone()),
                    Some(None) => StoredCells::Unreadable(BODY_UNPARSEABLE),
                    None => StoredCells::Unreadable(NOT_IN_LIBRARY),
                },
            }
        };
        routed_outputs(&live, me, tracks, &stored)
    };
    cache.log_unreadable(&outputs);
    outputs
}

/// A keyer on air now whose fill or key has lost its signal: its sources
/// read lost, exactly like a cell's (a stale one stays shown).
fn mark_lost_keyers(
    canvas: &mut HashMap<String, SourceState>,
    current: &multiview_engine::Drawn,
    defs: Option<&multiview_engine::keyer::KeyerDefinitions>,
) {
    for (k, def) in defs.iter().flat_map(|d| d.defs.iter().enumerate()) {
        let (Some(def), Ok(k)) = (def, u8::try_from(k)) else {
            continue;
        };
        if current.keyer_lost(k) {
            for id in std::iter::once(&def.fill_id).chain(def.key_id.as_ref()) {
                canvas.insert(id.to_string(), SourceState::NoSignal);
            }
        }
    }
}

/// Why a contributor session may not read a source's tally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributorReject {
    /// Not a contributor session (or revoked): 401.
    Unauthorized,
    /// A session for another object (or a play session): 403.
    Forbidden,
    /// The session ended, with its reason slug (`user-stopped`,
    /// `operator-ended`, `member-removed`, `engine-unlinked`,
    /// `organisation-ended`, `account-ended`, `taken-over`,
    /// `session-ended`): the stream sends `ended {reason}` and closes (410
    /// at open).
    Ended(&'static str),
    /// The authority cannot decide now: 503 at open; on an open stream the
    /// tally reads `unknown` after [`UNAVAILABLE_LIMIT`] answers in a row.
    Unavailable,
}

/// The contributor-session check (#1070): may the holder of `token` read the
/// tally of `source_id`, i.e. is its session's object exactly that source?
/// Implemented by the account-grant store; absent, only control-plane
/// principals may read. A check is a read: it must not hold, extend or ping
/// the session's redial grace.
pub trait ContributorAuthority: Send + Sync {
    /// `Ok` only when `token` is a live session for exactly `source_id`.
    ///
    /// # Errors
    /// The [`ContributorReject`] for any other case.
    fn authorize(&self, token: &str, source_id: &str) -> Result<(), ContributorReject>;
}

/// How often the stream sends a heartbeat.
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(1);
/// How often an open stream re-checks its credential (contributor sessions
/// and control-plane keys alike), on its own timer.
pub const REAUTH_EVERY: Duration = Duration::from_secs(2);
/// Consecutive `Unavailable` answers after which the stream reads `unknown`
/// (it stays open, and recovers on the next `Ok`).
pub const UNAVAILABLE_LIMIT: u32 = 3;
/// The reconnect delay the stream advertises (`retry:`), in milliseconds.
pub const RETRY_MS: u64 = 2_000;

/// The credential an open stream re-checks.
#[derive(Clone)]
enum Holder {
    Contributor(Arc<dyn ContributorAuthority>, String),
    Principal(axum::http::HeaderMap),
}

impl Holder {
    /// The key the stream limits count against (never the raw token).
    fn key(&self, principal: Option<&str>) -> String {
        use sha2::Digest;
        match self {
            Self::Contributor(_, token) => {
                let digest: [u8; 32] = sha2::Sha256::digest(token.as_bytes()).into();
                let mut short = [0_u8; 8];
                short.copy_from_slice(digest.get(..8).unwrap_or(&[0; 8]));
                let short = u64::from_be_bytes(short);
                format!("ces:{short:016x}")
            }
            Self::Principal(_) => format!("key:{}", principal.unwrap_or_default()),
        }
    }
}

fn reject_response(reject: ContributorReject) -> axum::response::Response {
    use axum::response::IntoResponse;
    let problem = match reject {
        ContributorReject::Unauthorized => {
            crate::problem::Problem::new(401, "unauthorized", "Missing or invalid credentials")
        }
        ContributorReject::Forbidden => {
            crate::problem::Problem::new(403, "forbidden", "Not this session's source")
        }
        ContributorReject::Ended(reason) => {
            crate::problem::Problem::new(410, "session-ended", "The contributor session ended")
                .with_detail(reason)
        }
        ContributorReject::Unavailable => {
            crate::problem::Problem::new(503, "unavailable", "The session authority is unavailable")
        }
    };
    problem.into_response()
}

/// The raw `Authorization: Bearer` token, if any.
fn bearer(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

/// A control-plane principal with Read on `source_id`, from `headers`.
fn principal_reads(
    state: &crate::state::AppState,
    headers: &axum::http::HeaderMap,
    source_id: &str,
) -> Result<crate::auth::Principal, axum::response::Response> {
    use axum::response::IntoResponse;
    let (mut parts, ()) = axum::http::Request::new(()).into_parts();
    parts.headers = headers.clone();
    let principal = crate::routes::authenticate_principal(&parts, state)
        .map_err(IntoResponse::into_response)?;
    principal
        .role
        .require(crate::auth::Action::Read)
        .map_err(IntoResponse::into_response)?;
    crate::auth::authorize_object(&principal, source_id).map_err(IntoResponse::into_response)?;
    Ok(principal)
}

/// Authorize a tally read of `source_id`: a contributor session for exactly
/// that source, or a control-plane principal with Read on its object.
fn authorize_read(
    state: &crate::state::AppState,
    parts: &axum::http::request::Parts,
    source_id: &str,
) -> Result<(Holder, Option<String>), axum::response::Response> {
    if let (Some(authority), Some(token)) =
        (state.contributor_authority.as_ref(), bearer(&parts.headers))
    {
        match authority.authorize(token, source_id) {
            Ok(()) => {
                return Ok((
                    Holder::Contributor(Arc::clone(authority), token.to_owned()),
                    None,
                ))
            }
            // Not a live contributor credential: try the control-plane path,
            // and answer 401 if that fails too.
            Err(ContributorReject::Unauthorized) => {}
            Err(other) => return Err(reject_response(other)),
        }
    }
    let principal = principal_reads(state, &parts.headers, source_id)?;
    Ok((
        Holder::Principal(parts.headers.clone()),
        Some(principal.key_id),
    ))
}

/// One SSE frame of `tally`, with `id:` = the stream sequence.
fn tally_frame(tally: &SourceTally, seq: u64) -> axum::response::sse::Event {
    axum::response::sse::Event::default()
        .event("tally")
        .id(seq.to_string())
        .data(serde_json::to_string(tally).unwrap_or_default())
}

/// The outcome of one re-check of an open stream.
enum Recheck {
    Live,
    Unavailable,
    End(&'static str),
}

fn recheck(state: &crate::state::AppState, holder: &Holder, source_id: &str) -> Recheck {
    match holder {
        Holder::Contributor(authority, token) => match authority.authorize(token, source_id) {
            Ok(()) => Recheck::Live,
            Err(ContributorReject::Unavailable) => Recheck::Unavailable,
            Err(ContributorReject::Ended(reason)) => Recheck::End(reason),
            Err(ContributorReject::Forbidden | ContributorReject::Unauthorized) => {
                Recheck::End("revoked")
            }
        },
        Holder::Principal(headers) => match principal_reads(state, headers, source_id) {
            Ok(_) => Recheck::Live,
            Err(_) => Recheck::End("revoked"),
        },
    }
}

/// `GET /api/v1/sources/{id}/tally`: a server-sent-event stream of the
/// source's tally. On connect (with or without `Last-Event-ID`) a `tally`
/// snapshot; then a `tally` event on every change, a `: hb` comment every
/// second. The credential is re-checked every [`REAUTH_EVERY`]: an ended
/// contributor session sends `ended {reason}` and closes; a revoked
/// credential sends `ended {"reason":"revoked"}` and closes; an unavailable
/// authority ([`UNAVAILABLE_LIMIT`] times in a row) reads `unknown` and keeps
/// the stream.
#[cfg_attr(
    feature = "openapi",
    utoipa::path(
        get,
        path = "/api/v1/sources/{id}/tally",
        tag = "sources",
        params(("id" = String, Path, description = "Source id.")),
        responses(
            (status = 200, description = "Server-sent events: `tally` (a SourceTally; snapshot on connect, then on change), `: hb` every second, `ended {reason}` when the contributor session ends (reason slug: user-stopped, operator-ended, member-removed, engine-unlinked, organisation-ended, account-ended, taken-over, session-ended) or the credential is revoked (`revoked`), or a newer stream of the same credential and source replaced this one (`replaced`; terminal: the client must not reconnect automatically). `on_programme` and `audible` are held for at least 1 s; `unknown` means not certain.", body = SourceTally, content_type = "text/event-stream"),
            (status = 401, description = "Missing, invalid or revoked credentials.", body = crate::problem::Problem),
            (status = 403, description = "Not this session's source, or not authorized to read it.", body = crate::problem::Problem),
            (status = 410, description = "The contributor session ended; `detail` is the reason slug.", body = crate::problem::Problem),
            (status = 429, description = "Too many open tally streams for this credential or this node. At the credential's limit, a stream for a source it already streams replaces its oldest one (which ends with `replaced`) instead, unless that one is younger than 10 s.", body = crate::problem::Problem),
            (status = 503, description = "The session authority is unavailable.", body = crate::problem::Problem),
        ),
    )
)]
pub(crate) async fn stream_tally(
    axum::extract::State(state): axum::extract::State<crate::state::AppState>,
    axum::extract::Path(source_id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
    use axum::response::IntoResponse;
    let (parts, _) = request.into_parts();
    let (holder, principal) = match authorize_read(&state, &parts, &source_id) {
        Ok(found) => found,
        Err(response) => return response,
    };
    let board = Arc::clone(&state.source_tally);
    let Some(slot) = board.open_stream(
        &holder.key(principal.as_deref()),
        &source_id,
        Instant::now(),
    ) else {
        return crate::problem::Problem::new(
            429,
            "too-many-streams",
            "Too many open tally streams",
        )
        .into_response();
    };
    let stream = async_stream::stream! {
        let mut rx = board.subscribe();
        let mut seq: u64 = 1;
        let mut last = board.get(&source_id);
        yield Ok::<_, std::convert::Infallible>(
            tally_frame(&last, seq).retry(Duration::from_millis(RETRY_MS)),
        );
        let mut beat = tokio::time::interval(HEARTBEAT_EVERY);
        beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        beat.tick().await;
        let mut reauth = tokio::time::interval(REAUTH_EVERY);
        reauth.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        reauth.tick().await;
        let mut unavailable: u32 = 0;
        loop {
            let mut heartbeat = false;
            tokio::select! {
                () = slot.replaced() => {
                    yield Ok(SseEvent::default()
                        .event("ended")
                        .data(serde_json::json!({ "reason": "replaced" }).to_string()));
                    break;
                }
                _ = beat.tick() => heartbeat = true,
                _ = reauth.tick() => {
                    match recheck(&state, &holder, &source_id) {
                        Recheck::Live => unavailable = 0,
                        Recheck::Unavailable => unavailable = unavailable.saturating_add(1),
                        Recheck::End(reason) => {
                            yield Ok(SseEvent::default()
                                .event("ended")
                                .data(serde_json::json!({ "reason": reason }).to_string()));
                            break;
                        }
                    }
                }
                res = rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
            }
            let now = if unavailable >= UNAVAILABLE_LIMIT {
                SourceTally::unknown(&source_id)
            } else {
                board.get(&source_id)
            };
            if now != last {
                seq += 1;
                yield Ok(tally_frame(&now, seq));
                last = now;
            } else if heartbeat {
                yield Ok(SseEvent::default().comment("hb"));
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A live run with an M/E: cam1 drawn on PGM, cam2 on PVW, phone and the
    /// cameras routed to the programme bus, every source live.
    fn me_run(now: Instant) -> TallyInputs {
        TallyInputs {
            engine_seen: Some(now),
            canvas: [("cam1".to_owned(), SourceState::Live)].into(),
            drawn: set(&["cam1"]),
            me: Some(MeTally {
                preview: set(&["cam2"]),
                preview_source: "cam2".into(),
                program_source: "cam1".into(),
                incoming: None,
            }),
            program_audio: set(&["cam1", "cam2", "phone"]),
            known: set(&["cam1", "cam2", "phone", "gfx", "clip"]),
            ..TallyInputs::default()
        }
    }

    fn state(inputs: &TallyInputs, id: &str, now: Instant) -> (SourceTallyState, bool) {
        let t = derive(inputs, id, now);
        (t.state, t.audible)
    }

    #[test]
    fn programme_is_what_was_drawn_and_preview_is_the_pvw_tally() {
        let now = Instant::now();
        let run = me_run(now);
        assert_eq!(
            state(&run, "cam1", now),
            (SourceTallyState::OnProgramme, true)
        );
        assert_eq!(
            state(&run, "cam2", now),
            (SourceTallyState::OnPreview, false)
        );
        assert_eq!(derive(&run, "cam1", now).programmes, vec!["main"]);
        // With an M/E only the programme source is heard.
        assert_eq!(
            state(&run, "phone", now),
            (SourceTallyState::NotUsed, false)
        );
    }

    #[test]
    fn during_a_fade_both_ends_are_heard() {
        let now = Instant::now();
        let mut run = me_run(now);
        run.me.as_mut().unwrap().incoming = Some("cam2".into());
        assert!(state(&run, "cam1", now).1);
        assert_eq!(
            state(&run, "cam2", now),
            (SourceTallyState::OnPreview, true)
        );
    }

    #[test]
    fn heard_but_not_seen_without_an_m_e() {
        let now = Instant::now();
        let mut run = me_run(now);
        run.me = None;
        assert_eq!(state(&run, "phone", now), (SourceTallyState::NotUsed, true));
        run.program_audio.remove("phone");
        assert_eq!(
            state(&run, "phone", now),
            (SourceTallyState::NotUsed, false)
        );
    }

    #[test]
    fn a_selected_source_with_no_picture_is_unknown() {
        let now = Instant::now();
        let mut run = me_run(now);
        run.missing = set(&["cam2"]);
        assert_eq!(derive(&run, "cam2", now), SourceTally::unknown("cam2"));
        // Drawn in one set and missing in another: it was on air.
        run.missing = set(&["cam1"]);
        assert_eq!(
            derive(&run, "cam1", now).state,
            SourceTallyState::OnProgramme
        );
    }

    #[test]
    fn a_gap_is_unknown_unless_the_source_was_seen_drawn() {
        let now = Instant::now();
        let mut run = me_run(now);
        run.gap = true;
        assert_eq!(
            derive(&run, "cam1", now).state,
            SourceTallyState::OnProgramme
        );
        assert_eq!(derive(&run, "cam2", now).state, SourceTallyState::Unknown);
        assert_eq!(derive(&run, "phone", now).state, SourceTallyState::Unknown);
    }

    #[test]
    fn a_media_player_alias_resolves_both_ways() {
        let now = Instant::now();
        let mut run = me_run(now);
        run.aliases.insert("clip".into(), "player1".into());
        // The compositor draws the player's store (a stinger clip).
        run.drawn.insert("player1".into());
        assert_eq!(
            derive(&run, "clip", now).state,
            SourceTallyState::OnProgramme
        );
        // And an M/E program source named by the source id is heard under it.
        run.drawn = set(&["clip"]);
        run.program_audio.insert("player1".into());
        run.me.as_mut().unwrap().program_source = "player1".into();
        assert_eq!(
            state(&run, "clip", now),
            (SourceTallyState::OnProgramme, true)
        );
    }

    fn live(
        bus: &str,
        audio: &str,
        pending_audio: Option<&str>,
    ) -> crate::output_routing::OutputLive {
        crate::output_routing::OutputLive {
            cells: crate::output_routing::CellOwners::default(),
            bus: bus.into(),
            since_tick: 0,
            pending: None,
            degraded: false,
            audio: Some(audio.into()),
            pending_audio: pending_audio.map(str::to_owned),
            private_audio: false,
            audio_outgoing: Vec::new(),
            audio_silenced: None,
        }
    }

    /// #1070 follow-up: a silenced return output does not hear what `audio`
    /// names; the outgoing end of a fade and a pending take still count.
    #[test]
    fn a_silenced_return_output_hears_only_its_fade_and_pending_ends() {
        use crate::output_routing::RoutingLive;
        let mut silenced = live("program", "src:guest", Some("src:host"));
        silenced.audio_silenced = Some("excluded:guest".into());
        silenced.audio_outgoing = vec!["src:bars".into()];
        let routing = RoutingLive {
            outputs: [("ret".to_owned(), silenced)].into(),
            ..RoutingLive::default()
        };
        let outputs = routed_outputs(&routing, None, &BTreeMap::new(), &|_| {
            StoredCells::Unreadable(NOT_IN_LIBRARY)
        });
        assert_eq!(outputs["ret"].audio, set(&["host", "bars"]));
    }

    /// The engine publishes the label a tick before the flag that belongs to
    /// it. A flag naming another source says nothing about the one named now:
    /// that one may be fading in, so it still counts as heard.
    #[test]
    fn a_silenced_flag_that_names_another_source_does_not_hide_the_carried_one() {
        use crate::output_routing::RoutingLive;
        let heard = |audio: &str, silenced: &str| {
            let mut output = live("program", audio, None);
            output.audio_silenced = Some(silenced.into());
            let routing = RoutingLive {
                outputs: [("ret".to_owned(), output)].into(),
                ..RoutingLive::default()
            };
            let tracks = BTreeMap::from([("mic".to_owned(), "guest".to_owned())]);
            routed_outputs(&routing, None, &tracks, &|_| {
                StoredCells::Unreadable(NOT_IN_LIBRARY)
            })
            .remove("ret")
            .unwrap()
            .audio
        };
        assert_eq!(heard("src:host", "excluded:guest"), set(&["host"]));
        assert_eq!(heard("src:host", "no_return"), set(&["host"]));
        assert!(heard("src:guest", "excluded:guest").is_empty());
        assert!(heard("track:mic", "excluded:guest").is_empty());
    }

    #[test]
    fn routed_outputs_count_only_direct_feeds_and_resolve_every_audio_label() {
        use crate::output_routing::RoutingLive;
        let now = Instant::now();
        let me = me_run(now).me;
        let tracks: BTreeMap<String, String> = [("eng".to_owned(), "phone".to_owned())].into();
        let output = |bus: &str, audio: &str| live(bus, audio, None);
        let live = RoutingLive {
            outputs: [
                ("direct".to_owned(), output("src:cam2", "src:cam2")),
                ("wall".to_owned(), output("aux:grid", "track:eng")),
                ("pvw".to_owned(), output("preview", "preview")),
                ("pgm".to_owned(), output("program", "program")),
            ]
            .into(),
            ..RoutingLive::default()
        };
        // `grid` is a readable stored layout binding a source of its own.
        let library = |id: &str| match id {
            "grid" => StoredCells::Known(vec!["cam9".to_owned()]),
            _ => StoredCells::Unreadable(NOT_IN_LIBRARY),
        };
        let outputs = routed_outputs(&live, me.as_ref(), &tracks, &library);
        assert_eq!(outputs["direct"].showing, set(&["cam2"]));
        // The preview bus is a monitor; a stored layout shows no source
        // directly (its cells are uncertain, see below).
        assert!(outputs["wall"].showing.is_empty());
        assert!(outputs["pvw"].showing.is_empty());
        assert!(outputs["pgm"].showing.is_empty());
        assert_eq!(
            outputs["wall"].audio,
            set(&["phone"]),
            "track: via its route"
        );
        assert_eq!(
            outputs["pvw"].audio,
            set(&["cam2"]),
            "preview: the PVW source"
        );
        assert!(outputs["pgm"].audio.is_empty());
        let mut run = me_run(now);
        run.outputs = outputs;
        let t = derive(&run, "cam2", now);
        assert_eq!(t.state, SourceTallyState::OnProgramme);
        assert_eq!(t.programmes, vec!["output:direct"]);
        assert!(t.audible);
        assert_eq!(state(&run, "phone", now), (SourceTallyState::NotUsed, true));
    }

    /// Review item 2: a camera in a stored layout on an output is never
    /// `not_used`. Control cannot prove a routed layout's cell drawn (no
    /// per-cell readback, no aux lifecycle), so it reads `unknown`; drawn
    /// on `main` it stays on programme. The library supplies the cells of a
    /// layout not yet landed; a pending layout's cells are uncertain too.
    #[test]
    fn a_stored_layout_on_an_output_makes_its_cameras_unknown_never_not_used() {
        use crate::output_routing::RoutingLive;
        let now = Instant::now();
        let mut pending = live("program", "program", None);
        pending.pending = Some(("aux:next".into(), 0));
        let readback = RoutingLive {
            outputs: [
                ("wall".to_owned(), live("aux:grid", "program", None)),
                ("out".to_owned(), pending),
            ]
            .into(),
            ..RoutingLive::default()
        };
        let library = |id: &str| match id {
            "grid" => StoredCells::Known(vec!["cam1".to_owned(), "gfx".to_owned()]),
            "next" => StoredCells::Known(vec!["clip".to_owned()]),
            _ => StoredCells::Unreadable(NOT_IN_LIBRARY),
        };
        let outputs = routed_outputs(&readback, None, &BTreeMap::new(), &library);
        assert_eq!(outputs["wall"].uncertain, set(&["cam1", "gfx"]));
        assert_eq!(outputs["out"].uncertain, set(&["clip"]));
        let mut run = me_run(now);
        run.outputs = outputs;
        // Without the layout, gfx would read not_used.
        assert_eq!(derive(&run, "gfx", now).state, SourceTallyState::Unknown);
        assert_eq!(derive(&run, "clip", now).state, SourceTallyState::Unknown);
        // Drawn on main: certain, on programme.
        let cam1 = derive(&run, "cam1", now);
        assert_eq!(cam1.state, SourceTallyState::OnProgramme);
        assert_eq!(cam1.programmes, vec![MAIN.to_owned()]);
        // A source in no layout is unaffected.
        assert_eq!(derive(&run, "phone", now).state, SourceTallyState::NotUsed);
    }

    /// Review item 3: once a fade is staged the engine label already names
    /// the destination; the source it fades from is still heard until the
    /// fade lands and must stay audible (the engine's `audio_outgoing`).
    #[test]
    fn a_staged_audio_fade_keeps_its_outgoing_source_heard() {
        use crate::output_routing::RoutingLive;
        let mut fading = live("program", "src:phone", None);
        fading.audio_outgoing = vec!["src:cam1".into()];
        let readback = RoutingLive {
            outputs: [("out".to_owned(), fading)].into(),
            ..RoutingLive::default()
        };
        let outputs = routed_outputs(&readback, None, &BTreeMap::new(), &|_| {
            StoredCells::Unreadable(NOT_IN_LIBRARY)
        });
        assert_eq!(outputs["out"].audio, set(&["cam1", "phone"]));
    }

    #[test]
    fn an_audio_change_keeps_the_outgoing_source_heard_while_it_lands() {
        use crate::output_routing::RoutingLive;
        let readback = RoutingLive {
            outputs: [(
                "out".to_owned(),
                live("program", "src:cam1", Some("src:phone")),
            )]
            .into(),
            ..RoutingLive::default()
        };
        let outputs = routed_outputs(&readback, None, &BTreeMap::new(), &|_| {
            StoredCells::Unreadable(NOT_IN_LIBRARY)
        });
        assert_eq!(outputs["out"].audio, set(&["cam1", "phone"]));
    }

    #[test]
    fn a_stale_or_missing_readback_is_unknown_never_a_stale_on_programme() {
        let now = Instant::now();
        let mut run = me_run(now);
        let later = now + STALE_AFTER + Duration::from_millis(1);
        assert_eq!(derive(&run, "cam1", later), SourceTally::unknown("cam1"));
        assert_eq!(
            derive(&run, "cam1", now + STALE_AFTER).state,
            SourceTallyState::OnProgramme,
            "fresh up to the bound"
        );
        run.engine_seen = None;
        assert_eq!(derive(&run, "cam1", now).state, SourceTallyState::Unknown);
    }

    #[test]
    fn a_lost_source_is_unknown_and_a_stale_frame_is_still_shown() {
        let now = Instant::now();
        let mut run = me_run(now);
        for lost in [SourceState::NoSignal, SourceState::Reconnecting] {
            run.canvas.insert("cam1".into(), lost);
            let t = derive(&run, "cam1", now);
            assert_eq!(t.state, SourceTallyState::Unknown, "{lost:?}");
            assert!(!t.audible && t.programmes.is_empty());
        }
        run.canvas.insert("cam1".into(), SourceState::Stale);
        assert_eq!(
            derive(&run, "cam1", now).state,
            SourceTallyState::OnProgramme
        );
    }

    #[test]
    fn a_source_not_on_this_run_is_unknown() {
        let now = Instant::now();
        assert_eq!(
            derive(&me_run(now), "elsewhere", now).state,
            SourceTallyState::Unknown
        );
    }

    #[test]
    fn the_board_holds_programme_and_audio_but_never_holds_over_unknown() {
        let t0 = Instant::now();
        let board = SourceTallyBoard::new();
        let mut run = me_run(t0);
        let _ = board.publish(&run, t0);
        assert_eq!(board.get("cam1").state, SourceTallyState::OnProgramme);
        // A cut: cam1 is no longer drawn nor heard, but stays up for HOLD.
        run.drawn = set(&["cam2"]);
        run.me.as_mut().unwrap().program_source = "cam2".into();
        run.me.as_mut().unwrap().preview = set(&["cam1"]);
        let t1 = t0 + HOLD.checked_sub(Duration::from_millis(1)).unwrap();
        run.engine_seen = Some(t1);
        let _ = board.publish(&run, t1);
        let held = board.get("cam1");
        assert_eq!(
            (held.state, held.audible),
            (SourceTallyState::OnProgramme, true)
        );
        assert_eq!(held.programmes, vec!["main"]);
        let t2 = t0 + HOLD;
        run.engine_seen = Some(t2);
        let _ = board.publish(&run, t2);
        let released = board.get("cam1");
        assert_eq!(
            (released.state, released.audible),
            (SourceTallyState::OnPreview, false)
        );
        // Unknown wins at once, and clears the hold.
        run.drawn = set(&["cam1"]);
        let _ = board.publish(&run, t2);
        run.canvas.insert("cam1".into(), SourceState::NoSignal);
        let _ = board.publish(&run, t2);
        assert_eq!(board.get("cam1"), SourceTally::unknown("cam1"));
    }

    #[test]
    fn the_board_notifies_only_on_change_and_drops_to_unknown_when_removed() {
        let now = Instant::now();
        let board = SourceTallyBoard::new();
        assert_eq!(board.get("cam1").state, SourceTallyState::Unknown);
        let mut rx = board.subscribe();
        let run = me_run(now);
        assert_eq!(board.publish(&run, now).len(), 5);
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        assert!(
            board.publish(&run, now).is_empty(),
            "same inputs: no change"
        );
        assert!(!rx.has_changed().unwrap());
        let mut gone = run.clone();
        gone.known.remove("cam1");
        let changed = board.publish(&gone, now);
        assert_eq!(changed, vec![SourceTally::unknown("cam1")]);
    }

    #[test]
    fn streams_are_limited_per_holder_and_in_total() {
        let board = SourceTallyBoard::new();
        let now = Instant::now();
        let mine: Vec<_> = (0..STREAMS_PER_HOLDER)
            .map(|i| board.open_stream("ces:a", &format!("cam{i}"), now).unwrap())
            .collect();
        assert!(board.open_stream("ces:a", "other", now).is_none());
        assert!(board.open_stream("ces:b", "cam0", now).is_some());
        drop(mine);
        assert!(
            board.open_stream("ces:a", "other", now).is_some(),
            "released on drop"
        );
        let many: Vec<_> = (0..STREAMS_TOTAL)
            .filter_map(|i| board.open_stream(&format!("k{i}"), "cam1", now))
            .collect();
        assert_eq!(many.len(), STREAMS_TOTAL);
        assert!(board.open_stream("another", "cam1", now).is_none());
    }

    /// Review item 4: a holder at its limit reconnecting to a source it
    /// already streams replaces its oldest stream of that source (which
    /// ends) instead of being refused; another source is still refused.
    #[tokio::test]
    async fn a_reconnect_to_the_same_source_replaces_the_oldest_stream() {
        let board = SourceTallyBoard::new();
        let t0 = Instant::now();
        let mut mine: Vec<_> = ["cam1", "cam2", "cam1", "cam3"]
            .iter()
            .map(|s| board.open_stream("ces:a", s, t0).unwrap())
            .collect();
        let later = t0 + REPLACE_MIN_AGE;
        assert!(board.open_stream("ces:a", "cam4", later).is_none(), "429");
        let newest = board.open_stream("ces:a", "cam1", later).expect("replaces");
        // The oldest cam1 stream (index 0) ended; the others did not.
        tokio::time::timeout(Duration::from_secs(1), mine[0].replaced())
            .await
            .expect("the oldest cam1 stream is told to end");
        for slot in &mine[1..] {
            assert!(
                tokio::time::timeout(Duration::from_millis(20), slot.replaced())
                    .await
                    .is_err()
            );
        }
        // Still at the limit: no slot leaked or double-released.
        assert_eq!(board.open_streams(), STREAMS_PER_HOLDER);
        assert!(board.open_stream("ces:a", "cam4", later).is_none());
        drop(mine.remove(0));
        assert_eq!(
            board.open_streams(),
            STREAMS_PER_HOLDER,
            "no double release"
        );
        assert!(
            board.open_stream("ces:a", "cam4", later).is_none(),
            "no double release"
        );
        drop(newest);
        assert_eq!(board.open_streams(), STREAMS_PER_HOLDER - 1);
        assert!(board.open_stream("ces:a", "cam4", later).is_some());
    }

    /// Lead's item 3: `replaced` is terminal, but clients that reconnect on
    /// it anyway cannot churn. Five clients of one holder on one source,
    /// each reopening as soon as it is replaced: within one
    /// [`REPLACE_MIN_AGE`] at most the first round of replacements happens,
    /// then every reopen is refused (429) until the streams age.
    #[tokio::test]
    async fn clients_reconnecting_on_replaced_cannot_evict_each_other_forever() {
        let board = SourceTallyBoard::new();
        let t0 = Instant::now();
        let mut slots: Vec<_> = (0..STREAMS_PER_HOLDER)
            .map(|_| board.open_stream("ces:a", "cam1", t0).unwrap())
            .collect();
        // The fifth client, and every replaced one reconnecting at once.
        let mut replaced = 0_usize;
        let mut refused = 0_usize;
        let mut now = t0;
        for _ in 0..100 {
            now += Duration::from_millis(50);
            match board.open_stream("ces:a", "cam1", now) {
                Some(slot) => {
                    replaced += 1;
                    slots.push(slot);
                }
                None => refused += 1,
            }
        }
        // 100 tries over 5 s: none of the open streams is 10 s old.
        assert_eq!(replaced, 0, "nothing young is replaced");
        assert_eq!(refused, 100);
        assert_eq!(board.open_streams(), STREAMS_PER_HOLDER);
        // Once old enough, one reconnect replaces one stream, and the new
        // stream is itself protected for REPLACE_MIN_AGE.
        let aged = t0 + REPLACE_MIN_AGE;
        let newest = board.open_stream("ces:a", "cam1", aged).expect("replaces");
        assert_eq!(board.open_streams(), STREAMS_PER_HOLDER);
        let soon = aged + Duration::from_millis(50);
        let second = board
            .open_stream("ces:a", "cam1", soon)
            .expect("the next oldest");
        drop((newest, second, slots));
        assert_eq!(board.open_streams(), 0);
    }
}
