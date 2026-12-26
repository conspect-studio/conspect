//! The compositor **drive loop** (invariants #1 and #2).
//!
//! At every output tick the drive loop:
//!
//! 1. **Samples** each tile's [`TileStore`] *without blocking* — it reads the
//!    last-good frame (or, if the tile has never produced one or has starved
//!    past its no-signal threshold, falls back to a `NoSignal` slate card). It
//!    **never awaits an input**: a dead, stalled, or empty producer simply
//!    yields its held/placeholder frame.
//! 2. **Assembles** the composite request from the active [`Layout`], mapping
//!    each cell's normalized rectangle to canvas pixels.
//! 3. **Invokes** the configured compositor backend
//!    ([`multiview_compositor::backend::RunBackend`] — the pure-Rust CPU
//!    reference by default, or the GPU compositor with CPU fallback when a run
//!    prefers the GPU) to produce exactly one tagged output [`Nv12Image`] for
//!    the tick.
//!
//! The result is one valid composited frame per tick, on time, forever —
//! regardless of input health. The loop holds no locks an input could hold and
//! makes no `.await` on any input (it is fully synchronous).
//!
//! ## Pooled per-tick scratch (no per-tick churn)
//!
//! The resolve step needs three small scratch buffers each tick — the `held`
//! Arc vector keeping each sampled frame alive, the `placements` vector, and the
//! store observation table. These come from a **pool reused across ticks**
//! (`ComposeScratch`, held behind a [`RefCell`]) that is cleared-and-refilled,
//! never reallocated, so the protected output clock does no per-tick scratch
//! allocation in steady state (CLAUDE.md safety rule §5: "frame buffers come from
//! per-device pools allocated at start, never per-frame"). The pool grows at most
//! once per layout-geometry (when a larger cell count first appears) and then
//! stays stable — a bounded, one-time reservation, never proportional to the tick
//! count. The pool is single-threaded (the drive composes on exactly one thread,
//! the output clock), so the `RefCell` is never contended and the borrow never
//! crosses an `.await`; invariant #1 (wait-free on the hot path) holds by
//! construction. The composited canvas itself is the one genuine per-tick
//! allocation the compositor backend must produce — it is **moved** into the
//! returned frame, never copied here.
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use multiview_compositor::backend::{RunBackend, RunBackendKind};
use multiview_compositor::blend::LinearRgba;
use multiview_compositor::key::{SceneMember, SceneMerge, TileGroup};
use multiview_compositor::mask::{MaskShape, WipeMask};
use multiview_compositor::offclock::{FrameJob, JobMeta, SharedKey, SharedTile};

/// The source metadata of one composite, carried with its job so an adopted
/// late frame reports the sources it actually shows (issue #415).
#[derive(Debug, Clone, Default)]
struct FrameMeta {
    source_states: HashMap<String, SourceState>,
    source_times: HashMap<String, multiview_framestore::tile::SourceFrameTime>,
    source_pictures: SourcePictures,
    mix: Option<MixOverlay>,
    drawn: Drawn,
}

/// What a frame actually drew from sources (#1070 tally): the ids whose own
/// picture (a real frame, never a slate) was placed with a non-zero weight —
/// layout cells, the incoming picture of an AUTO while it contributes, the
/// stinger clip's player — and a bitmask of the keyers drawn (by index;
/// resolve fill/key ids through the keyer definitions).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drawn {
    /// Source (or player) ids, in drawing order, without duplicates.
    pub sources: Vec<String>,
    /// Ids selected onto this frame with a weight whose own picture is not
    /// there (a cell's slate, an incoming or stinger source with no fresh
    /// frame): the picture on air is not the contributor's.
    pub missing: Vec<String>,
    /// Bit `k` set when keyer `k` was drawn with a non-zero weight.
    pub keyers: u32,
    /// Bit `k` set when keyer `k` was engaged at a weight with no picture
    /// to draw (its fill and key are missing).
    pub keyers_missing: u32,
    /// Bit `k` set when keyer `k` was engaged at a weight while its fill or
    /// key had lost its signal (`Reconnecting` / `NoSignal`).
    pub keyers_lost: u32,
}

impl Drawn {
    fn add(&mut self, id: &str) {
        if !self.sources.iter().any(|s| s == id) {
            self.sources.push(id.to_owned());
        }
    }

    fn lost(&mut self, id: &str) {
        if !self.missing.iter().any(|s| s == id) {
            self.missing.push(id.to_owned());
        }
    }

    /// Whether `id` was drawn.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.sources.iter().any(|s| s == id)
    }

    /// Whether keyer `k` was drawn.
    #[must_use]
    pub fn keyer(&self, k: u8) -> bool {
        k < 32 && self.keyers & (1 << k) != 0
    }

    /// Whether keyer `k` was selected with a weight but had nothing to draw.
    #[must_use]
    pub fn keyer_missing(&self, k: u8) -> bool {
        k < 32 && self.keyers_missing & (1 << k) != 0
    }

    /// Whether keyer `k` was on air while a source of it had lost signal.
    #[must_use]
    pub fn keyer_lost(&self, k: u8) -> bool {
        k < 32 && self.keyers_lost & (1 << k) != 0
    }
}
use multiview_compositor::pipeline::{CanvasColor, Nv12Image};
use multiview_core::layout::Layout;
use multiview_core::switcher::Rgb8;
use multiview_core::time::{MediaTime, Rational};
use multiview_core::traits::SourceState;
use multiview_framestore::TileStore;

use crate::clock::Tick;
use crate::error::{Error, Result};
use crate::keyer::{
    DrawRole, KeyerDraw, KeyerFamily, KeyerFly, KeyerParams, TieEnvelope, MAX_KEYERS,
};
use crate::slate::{failover_slate_image, FailoverSlate};

/// Scratch slots reserved for keyer tiles on every compose (fill and key per
/// keyer, DSKs and USKs), so `scratch_reservations` never depends on keyer
/// state.
const KEYER_TILES: usize = 2 * MAX_KEYERS;

/// The picture each cell-bound source contributed to a frame, `None` when it
/// had none. Shared, so passing it on costs one handle.
pub type SourcePictures = Arc<HashMap<String, Option<Arc<Nv12Image>>>>;

/// A frame composited for one output tick: the tagged canvas image, its
/// presentation timestamp, and the per-source states sampled this tick.
///
/// The states drive telemetry (the tile state machine) and the degradation
/// loop; the `pts` is re-stamped onto every output packet downstream
/// (invariant #3).
#[derive(Debug, Clone)]
pub struct CompositedFrame {
    /// The tick this frame was produced for.
    pub tick: Tick,
    /// The tagged output canvas (NV12, BT.709 limited per the canvas).
    ///
    /// Shared, never copied on the clock thread (#311): every consumer of the
    /// tick (encode hand-off, preview, display, NDI, the held last-good frame)
    /// takes an `Arc` clone of the one composited canvas.
    pub canvas: Arc<Nv12Image>,
    /// Per-source lifecycle state sampled this tick (`source_id -> state`).
    ///
    /// Includes every cell-bound source; a cell with no bound source is omitted.
    pub source_states: HashMap<String, SourceState>,
    /// Original source time of the picture actually selected for each visible tile.
    /// Missing metadata means captions stay hidden rather than follow output time.
    pub source_times: HashMap<String, multiview_framestore::tile::SourceFrameTime>,
    /// The pictures this frame was made from: every source in `source_states`.
    /// Whoever judges the picture on air must use these. A store may already
    /// hold a newer one (#773).
    pub source_pictures: SourcePictures,
    /// `true` when this is a **last-good repeat** the cadence-hold path re-emitted
    /// under a fresh tick (ADR-T018) rather than a fresh composite. A per-tick
    /// projection with an expensive stage (content-fault probes) should skip that
    /// work on repeats and reuse its last result: the canvas did not change, and
    /// paying the cost on every catch-up tick is what starved the loop (#143).
    pub repeat: bool,
    /// ADR-0104 §3/§4: the AUTO dissolve drawn into this frame, if any — the
    /// incoming source and `(elapsed, duration)` output ticks. Program audio
    /// derives its crossfade from it; tally and `source_states` do not.
    pub mix: Option<MixOverlay>,
    /// The source pictures this frame actually drew ([`Drawn`]): what a
    /// contributor tally must follow, never the bindings alone.
    pub drawn: Drawn,
}

/// How the incoming picture of an AUTO is drawn over the outgoing one
/// (ADR-0104 §3, ADR-0112). `Copy` and allocation-free: it is re-derived from
/// the machine's transition descriptor on every tick of a flight.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[non_exhaustive]
pub enum TransitionStyle {
    /// A dissolve: the incoming picture at `elapsed / duration`.
    #[default]
    Mix,
    /// Dip through a solid colour: the colour fades up over the outgoing
    /// picture until `switch_point`, then the incoming picture fades up over
    /// the colour (ADR-0112 §2).
    Dip {
        /// The colour dipped through.
        color: Rgb8,
        /// Where the outgoing/incoming swap happens, in `(0, 1)`.
        switch_point: Rational,
    },
    /// A wipe: the incoming picture drawn through a moving mask, with an
    /// optional solid border band just outside the edge (ADR-0112 §3).
    Wipe {
        /// The mask shape.
        shape: MaskShape,
        /// The pattern origin, normalised to the canvas.
        origin: [f32; 2],
        /// Mirror the travel direction.
        reverse: bool,
        /// Soft-edge width, a fraction of the canvas height.
        softness: f32,
        /// Border band width, a fraction of the canvas height (`0` is none).
        border_width: f32,
        /// The border band's colour; `None` is no band.
        border_color: Option<Rgb8>,
    },
}

/// One AUTO transition step: `source` drawn full-canvas at `elapsed /
/// duration`, in the given [`TransitionStyle`].
#[derive(Debug, Clone, PartialEq)]
pub struct MixOverlay {
    /// The incoming (Preview) source.
    pub source: String,
    /// Ticks since the AUTO started (`0..duration`).
    pub elapsed: u32,
    /// The AUTO duration in output ticks (`>= 1`).
    pub duration: u32,
    /// The tick the AUTO started on: identifies one flight, so two
    /// consecutive AUTOs between the same sources are distinct (SW2-04).
    pub start: i128,
    /// How the step is drawn (dissolve, dip, ...).
    pub style: TransitionStyle,
    /// Output ticks of Program audio crossfade left from this frame (this
    /// one included) to the end of the take's window: `duration - elapsed`
    /// for a MIX/DIP/WIPE, and the mix window's exclusive end minus this
    /// frame for a stinger, whose `elapsed` is `k + 1` for its video weight
    /// (review SA-3). The audio consumer ramps over exactly this budget.
    pub audio_remaining: u32,
    /// The canvas `(width, height)` the step is drawn on (a WIPE mask is
    /// evaluated in canvas coordinates).
    pub canvas: (u32, u32),
}

impl MixOverlay {
    /// The incoming picture's WIPE mask at this step (no border band), or
    /// `None` for another style. The canvas size is the mask's own.
    #[must_use]
    pub fn wipe_mask(&self) -> Option<WipeMask> {
        match self.style {
            TransitionStyle::Wipe {
                shape,
                origin,
                reverse,
                softness,
                border_width,
                border_color,
            } => Some(WipeMask::new(
                shape,
                self.opacity(),
                self.canvas.0,
                self.canvas.1,
                origin,
                reverse,
                softness,
                if border_color.is_some() {
                    border_width
                } else {
                    0.0
                },
            )),
            _ => None,
        }
    }

    /// The scene merge of a key-changing transition at this step (design
    /// note §3.2, K3): MIX `p`, DIP `dip_weights` in `colour`, WIPE the mask.
    /// A key-only transition (`background` false) draws a DIP as a MIX.
    #[must_use]
    pub fn scene_merge(&self, colour: LinearRgba, background: bool) -> SceneMerge {
        match self.style {
            TransitionStyle::Dip { switch_point, .. } if background => {
                let (d, i) = multiview_core::switcher::kernel::dip_weights(
                    self.elapsed,
                    self.duration,
                    switch_point,
                );
                SceneMerge::Dip { colour, d, i }
            }
            TransitionStyle::Wipe { .. } => match self.wipe_mask() {
                Some(mask) => SceneMerge::Wipe { mask },
                None => SceneMerge::Mix { p: self.opacity() },
            },
            _ => SceneMerge::Mix { p: self.opacity() },
        }
    }

    /// [`Self::tie_envelope`] for a transition that does (`background`) or
    /// does not move the background: a key-only DIP draws as a MIX (design
    /// note §4), so its keys follow `p`.
    #[must_use]
    pub fn envelope(&self, background: bool) -> TieEnvelope {
        match self.style {
            TransitionStyle::Dip { .. } if !background => TieEnvelope::mix(self.opacity()),
            _ => self.tie_envelope(),
        }
    }

    /// The incoming tile's opacity for this frame.
    #[must_use]
    pub fn opacity(&self) -> f32 {
        let Ok(duration) = multiview_core::switcher::FrameCount::try_from(self.duration.max(1))
        else {
            return 1.0;
        };
        multiview_core::switcher::kernel::opacity(multiview_core::switcher::Progress::new(
            self.elapsed.min(self.duration),
            duration,
        ))
    }

    /// The weight of the incoming (Preview) picture on this step: the MIX
    /// opacity, the DIP incoming contribution `i` (0 before the switch
    /// point), or the WIPE edge position (0 covers nothing). Zero means the
    /// incoming source does not contribute to the frame (tally, review F4).
    #[must_use]
    pub fn incoming_weight(&self) -> f32 {
        match self.style {
            TransitionStyle::Mix | TransitionStyle::Wipe { .. } => self.opacity(),
            TransitionStyle::Dip { switch_point, .. } => {
                multiview_core::switcher::kernel::dip_weights(
                    self.elapsed,
                    self.duration,
                    switch_point,
                )
                .1
            }
        }
    }

    /// The weights a tied downstream keyer draws on this step (ADR-0113 §4):
    /// MIX `p` going on and `1 − p` going off, with `p` the same opacity the
    /// incoming tile uses; DIP the incoming contribution `i` going on and
    /// `1 − d` going off, with the same `dip_weights` the transition tiles use;
    /// WIPE the transition's mask `m(x, y)` going on and its complement going
    /// off (K3).
    #[must_use]
    pub fn tie_envelope(&self) -> TieEnvelope {
        match self.style {
            TransitionStyle::Mix => TieEnvelope::mix(self.opacity()),
            TransitionStyle::Dip { switch_point, .. } => {
                let (dip, incoming) = multiview_core::switcher::kernel::dip_weights(
                    self.elapsed,
                    self.duration,
                    switch_point,
                );
                TieEnvelope {
                    going_on: incoming,
                    going_off: 1.0 - dip,
                    wipe: None,
                }
            }
            // K3 (design note §3.2): the per-pixel envelope, `m(x, y)` going
            // on and `1 − m(x, y)` going off, in canvas coordinates, from the
            // same mask the incoming tile is drawn through (no border band).
            TransitionStyle::Wipe { .. } => match self.wipe_mask() {
                Some(mask) => TieEnvelope::wipe(self.opacity(), mask),
                None => TieEnvelope::mix(self.opacity()),
            },
        }
    }
}

impl CompositedFrame {
    /// The presentation timestamp of this frame.
    #[must_use]
    pub const fn pts(&self) -> MediaTime {
        self.tick.pts
    }
}

/// Drives the configured compositor backend once per output tick over a fixed
/// set of per-source [`TileStore`]s and a (hot-swappable) [`Layout`].
///
/// The drive loop owns shared [`Arc`] handles to each source's frame store; the
/// decoders publish into the *same* stores concurrently. Reading is lock-free
/// and never blocks (the framestore guarantees a definite answer every time), so
/// the loop upholds invariant #1 even when every input is absent.
///
/// The payload `T` is the per-tile frame type the stores hold. The default
/// [`CompositorDrive<Nv12Image>::compose`] holds [`Nv12Image`] directly and
/// dispatches the composite through the configured
/// [`RunBackend`] — the CPU
/// reference by default, or the wgpu GPU compositor (with CPU fallback) when a
/// run injects a GPU-preferred backend via [`CompositorDrive::with_backend`].
/// State sampling ([`CompositorDrive::sample_states`]) is available for any `T`.
pub struct CompositorDrive<T> {
    /// Per-source last-good-frame stores, keyed by source id.
    stores: HashMap<String, Arc<TileStore<T>>>,
    /// Bumped whenever any cell's binding may have changed. One integer compare
    /// per tick tells the run its consumers changed.
    layout_generation: u64,
    /// The active layout (hot-swappable via [`CompositorDrive::set_layout`]).
    layout: Arc<Layout>,
    /// Stable draw order changes with geometry, not source rebinds.
    draw_order: Vec<usize>,
    /// Cell-id → layout cell index, populated via
    /// [`CompositorDrive::with_cell_ids`] / [`CompositorDrive::set_cell_ids`].
    ///
    /// This is the O(1) lookup that makes [`CompositorDrive::rebind_cell`] a pure
    /// pointer re-point: it resolves a cell id to its position in `layout.cells`
    /// so the binding can be mutated in place **without** a full `solve_layout` /
    /// `validate` re-solve (a pure source re-point leaves geometry unchanged, so
    /// revalidation is unnecessary — RT-6 / ADR-0034). Empty when no ids were
    /// supplied (the drive then has no addressable cells to re-point, and
    /// `rebind_cell` is an honest error).
    cell_index: HashMap<String, usize>,
    /// The fixed canvas color (ADR-C001 SDR BT.709 limited by default).
    canvas_color: CanvasColor,
    /// The "no signal" slate card, composited for a down tile that has **no**
    /// per-cell failover policy supplied (the default / back-compat path — the
    /// caller-provided card, byte-identical to the prior behaviour).
    nosignal_card: Arc<Nv12Image>,
    /// Per-cell failover-slate policy (`on_loss`), aligned with `layout.cells`
    /// order — `cell_slates[i]` is the policy for `layout.cells[i]` (ADR-0027 /
    /// ADR-0030). Populated via [`CompositorDrive::with_cell_slates`] /
    /// [`CompositorDrive::set_cell_slates`]. **Empty** (the default) means every
    /// down cell shows `nosignal_card`, exactly as before. When present, a down
    /// cell shows the slate its policy selects (`Bars` / `NoSignal` / `Black`),
    /// built once and cached in `slate_cache`.
    cell_slates: Vec<FailoverSlate>,
    /// The per-policy slate-image cache + build odometer. Each distinct
    /// [`FailoverSlate`] image is built **once** at canvas size (lazily, on first
    /// use) and reused every tick — the protected output clock does no per-tick
    /// slate allocation (invariant #1). Behind a [`RefCell`] so the lazy build
    /// runs under `compose`'s `&self`; the drive composes on exactly one thread
    /// (the output clock), so the cell is never contended and the borrow never
    /// crosses an `.await`.
    slate_cache: RefCell<SlateCache>,
    /// The canvas background (linear canvas-gamut), shown where no tile covers.
    background: LinearRgba,
    /// The compositor backend the per-tick composite dispatches through.
    ///
    /// Defaults to the CPU reference ([`RunBackend::cpu`]) so an unconfigured
    /// drive is byte-for-byte the prior behaviour. A run that prefers the GPU
    /// injects a GPU-or-CPU-fallback backend via [`CompositorDrive::with_backend`]
    /// (the GPU is degradation-safe: a missing/failed adapter falls back to the
    /// CPU reference, never stalling the output clock — invariant #1).
    backend: RunBackend,
    /// Pooled per-tick resolve scratch (the `held` Arc vector, `placements`, and
    /// the store observation table), reused tick-over-tick instead of reallocated
    /// every tick on the output clock (CLAUDE.md safety rule §5). Behind a
    /// [`RefCell`] so [`CompositorDrive::compose`] keeps its `&self` signature
    /// (it is called on immutable drives in tests and by-reference from the
    /// runtime); the drive composes on exactly one thread (the output clock), so
    /// the cell is never contended and the borrow never crosses an `.await`.
    /// Only the `Nv12Image` payload uses the scratch (the resolve step is
    /// monomorphic over [`Nv12Image`]); a non-`Nv12Image` drive simply never
    /// borrows it.
    scratch: RefCell<ComposeScratch>,
    /// ADR-0104 §3: the incoming source of an AUTO dissolve and its opacity,
    /// drawn as one extra full-canvas tile above every layout cell in the SAME
    /// composite pass. `None` outside a dissolve (the steady state).
    mix_overlay: Option<MixOverlay>,
    /// The style the next/active overlay is drawn in (ADR-0112).
    transition_style: TransitionStyle,
    /// The DIP colour as a 2x2 canvas-coded solid image, scaled to the full
    /// canvas at composite time. Built once per distinct colour (never per
    /// tick) by [`CompositorDrive::set_transition_style`].
    transition_fill: Option<(Rgb8, Arc<Nv12Image>)>,
    /// Odometer of `transition_fill` builds (the no-per-tick-allocation gate).
    transition_fill_builds: u64,
    /// ADR-0112 §5: the stinger clip's media player, drawn as one more
    /// full-canvas tile above every other tile (its own alpha, else opaque)
    /// while its clip window is open. `None` outside a stinger clip.
    /// The stinger clip's player store (ADR-0112 §5): an `Arc` of the
    /// registered store, so starting a clip clones a pointer and never
    /// allocates on the tick (review SA-5).
    stinger_clip: Option<Arc<TileStore<T>>>,
    /// ADR-0113: this tick's downstream keyer draws (ascending z), set by the
    /// switcher frame hook. Drawn above the layout and the transition tiles
    /// in the same pass. All `None` without keyers (the steady state).
    /// Boxed once at construction (never per tick) to keep the drive small.
    keyers: Box<[Option<KeyerDraw>; MAX_KEYERS]>,
    /// This tick's keyer health from the hook (#1070 tally), copied into
    /// [`Drawn`].
    keyer_health: crate::keyer::KeyerHealth,
    /// Whether the background takes part in the transition in flight
    /// (K3): `false` for a key-only transition, which draws no incoming
    /// picture or DIP colour and keeps Program audio on the outgoing source.
    transition_background: bool,
    /// The DIP colour in linear canvas light (for a key-changing DIP merge),
    /// derived once per colour from `transition_fill`.
    transition_colour: LinearRgba,
    /// Bumped by every change to what a composite draws other than the
    /// source frames' contents (layout, bindings, stores, slates, transition
    /// step and style, downstream keyer draws). A GPU backend's CPU fallback hands a late result to a
    /// later frame only under the same epoch (issue #415 review MC-1), so a
    /// scene a hook staged and then rolled back never reaches the output.
    scene_epoch: u64,
    /// Bumped only by [`Self::insert_store`] / [`Self::remove_store`], so a
    /// frame hook can tell in one integer compare that the store set changed
    /// (issue #464: a live-added source joins the M/E's prime set).
    stores_generation: u64,
}

impl<T> CompositorDrive<T> {
    /// Build a drive loop for `layout` with per-source frame `stores`.
    ///
    /// `nosignal_card` is the slate composited for any tile whose source is
    /// absent / `NoSignal`. `background` fills uncovered canvas pixels.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidLayout`] if the layout fails
    /// [`Layout::validate`].
    pub fn new(
        layout: Arc<Layout>,
        stores: HashMap<String, Arc<TileStore<T>>>,
        nosignal_card: Nv12Image,
        canvas_color: CanvasColor,
        background: LinearRgba,
    ) -> Result<Self> {
        layout
            .validate()
            .map_err(|e| Error::InvalidLayout(e.to_string()))?;
        Ok(Self {
            stores,
            layout_generation: 0,
            draw_order: draw_order(&layout),
            layout,
            cell_index: HashMap::new(),
            canvas_color,
            nosignal_card: Arc::new(nosignal_card),
            cell_slates: Vec::new(),
            slate_cache: RefCell::new(SlateCache::default()),
            background,
            backend: RunBackend::cpu(),
            scratch: RefCell::new(ComposeScratch::default()),
            mix_overlay: None,
            transition_style: TransitionStyle::Mix,
            transition_fill: None,
            transition_fill_builds: 0,
            stinger_clip: None,
            keyers: Box::new([const { None }; MAX_KEYERS]),
            keyer_health: crate::keyer::KeyerHealth::default(),
            transition_background: true,
            transition_colour: LinearRgba::opaque(0.0, 0.0, 0.0),
            scene_epoch: 0,
            stores_generation: 0,
        })
    }

    /// Draw the stinger clip from `player`'s store on top of the next
    /// composites (ADR-0112 §5), or stop with `None`. Pure state with no
    /// allocation (review SA-5): the registered store's `Arc` is cloned.
    /// Only a fresh frame is drawn; a stale or missing frame, or an
    /// unregistered player (no store), draws nothing (never a slate on
    /// Program), so this never fails.
    pub fn set_stinger_clip(&mut self, player: Option<&str>) {
        let next = player
            .and_then(|player| self.stores.get(player))
            .map(Arc::clone);
        let same = match (&self.stinger_clip, &next) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            // What the composite draws changed (the clip tile), so a late
            // GPU fallback result from before must not stand in for it
            // (issue #415 review MC-1).
            self.scene_epoch = self.scene_epoch.wrapping_add(1);
        }
        self.stinger_clip = next;
    }

    /// The stinger clip's player id, while a clip with a registered store is
    /// drawn.
    #[must_use]
    pub fn stinger_clip(&self) -> Option<&str> {
        self.stinger_clip.as_deref().map(TileStore::id)
    }

    /// Draw `source` as one full-canvas tile at `elapsed / duration` above
    /// the layout in the next composites (an AUTO dissolve, ADR-0104 §3), or
    /// clear it with `None`. Pure state: no wait, no re-solve; the id is
    /// allocated once per dissolve, not per tick. The overlay source is not
    /// reported in `source_states` — tally and program audio selection follow
    /// the layout's cells, never the incoming tile.
    ///
    /// # Errors
    /// [`Error::Rebind`] if `source` has no registered store; the overlay is
    /// then cleared, never drawn from a guessed store.
    pub fn set_mix_overlay(&mut self, overlay: Option<(&str, u32, u32, i128)>) -> Result<()> {
        let audio = overlay.map(|(_, elapsed, duration, _)| duration.saturating_sub(elapsed));
        self.set_mix_overlay_with_audio(overlay, audio.unwrap_or(0))
    }

    /// [`Self::set_mix_overlay`] with the Program audio crossfade's remaining
    /// tick budget given explicitly ([`MixOverlay::audio_remaining`]), for a
    /// step whose video weight is not `elapsed / duration` of its audio
    /// window (a stinger's mix, ADR-0112 §5).
    ///
    /// # Errors
    /// As [`Self::set_mix_overlay`].
    pub fn set_mix_overlay_with_audio(
        &mut self,
        overlay: Option<(&str, u32, u32, i128)>,
        audio_remaining: u32,
    ) -> Result<()> {
        let Some((source, elapsed, duration, start)) = overlay else {
            self.mix_overlay = None;
            return Ok(());
        };
        if !self.stores.contains_key(source) {
            self.mix_overlay = None;
            return Err(Error::Rebind(format!(
                "mix source {source:?} has no registered store"
            )));
        }
        let duration = duration.max(1);
        let style = self.transition_style;
        let canvas = (self.layout.canvas.width, self.layout.canvas.height);
        match &mut self.mix_overlay {
            Some(mix) if mix.source == source => {
                mix.elapsed = elapsed;
                mix.duration = duration;
                mix.start = start;
                mix.style = style;
                mix.audio_remaining = audio_remaining;
                mix.canvas = canvas;
            }
            slot => {
                *slot = Some(MixOverlay {
                    source: source.to_owned(),
                    elapsed,
                    duration,
                    start,
                    style,
                    audio_remaining,
                    canvas,
                });
            }
        }
        Ok(())
    }

    /// How many times a DIP colour fill was built: once per distinct colour
    /// change, never per tick (invariant #1 allocation gate).
    #[must_use]
    pub fn transition_fill_builds(&self) -> u64 {
        self.transition_fill_builds
    }

    /// The active transition style (ADR-0112).
    #[must_use]
    pub fn transition_style(&self) -> TransitionStyle {
        self.transition_style
    }

    /// Whether the background takes part in the transition in flight (K3:
    /// `false` draws a key-only transition). Pure state, set by the frame
    /// hook from the machine's armed set; a change bumps the scene epoch.
    pub fn set_transition_background(&mut self, background: bool) {
        if self.transition_background != background {
            self.transition_background = background;
            self.scene_epoch = self.scene_epoch.wrapping_add(1);
        }
    }

    /// Whether the background takes part in the transition in flight.
    #[must_use]
    pub const fn transition_background(&self) -> bool {
        self.transition_background
    }

    /// Whether any keyer draw is in a changing scene (an armed USK going on
    /// or off): the frame then composes with scene groups (design note
    /// §3.2). A fixed-array scan.
    fn key_changing(&self) -> bool {
        self.keyers
            .iter()
            .flatten()
            .any(|d| matches!(d.role, DrawRole::In | DrawRole::Out))
    }

    /// The active mix overlay, if any.
    #[must_use]
    pub fn mix_overlay(&self) -> Option<&MixOverlay> {
        self.mix_overlay.as_ref()
    }

    /// Install this tick's downstream keyer draws (ADR-0113 §3) by swapping
    /// them with `draws`; the previous draws come back in `draws`, so the
    /// caller drops their `Arc`s (refcount decrements, no allocation).
    ///
    /// A change of what the keyers draw (a keyer on or off, its weight,
    /// rectangle or parameters, a key source gained or lost) bumps the scene
    /// epoch (issue #415 review MC-1): a late off-clock result composed under
    /// other keyer draws is never adopted. A new fill/key frame alone is
    /// source content and keeps the epoch, as a cell's new frame does.
    /// Allocation-free.
    pub fn set_keyer_draws(&mut self, draws: &mut [Option<KeyerDraw>; MAX_KEYERS]) {
        std::mem::swap(&mut *self.keyers, draws);
        let changed = self
            .keyers
            .iter()
            .zip(draws.iter())
            .any(|(new, old)| !same_keyer_scene(new.as_ref(), old.as_ref()));
        if changed {
            self.scene_epoch = self.scene_epoch.wrapping_add(1);
        }
    }

    /// Install this tick's keyer health (#1070 tally), reported in the
    /// frame's [`Drawn`]. `Copy`, no allocation.
    pub fn set_keyer_health(&mut self, health: crate::keyer::KeyerHealth) {
        self.keyer_health = health;
    }

    /// The installed keyer draws.
    #[must_use]
    pub fn keyer_draws(&self) -> &[Option<KeyerDraw>; MAX_KEYERS] {
        &self.keyers
    }

    /// Settle the installed keyer draws in place after a rejected frame
    /// (`settle` changes weights or rebuilds resting draws; no allocation).
    ///
    /// Bumps the scene epoch (issue #415) only when the settled draws differ
    /// from the installed ones: a late off-clock result of a scene the settle
    /// changed is never adopted, while a deadline miss that changes nothing
    /// (the steady state, or no keyers at all) keeps the epoch, so a slow
    /// CPU-fallback job can still be adopted (#443 review INV-MC-1).
    pub fn settle_keyer_draws_with(
        &mut self,
        settle: impl FnOnce(&mut [Option<KeyerDraw>; MAX_KEYERS]),
    ) {
        let before: [Option<KeyerSceneKey>; MAX_KEYERS] = self
            .keyers
            .each_ref()
            .map(|d| d.as_ref().map(KeyerSceneKey::of));
        settle(&mut self.keyers);
        let changed = before
            .iter()
            .zip(self.keyers.iter())
            .any(|(old, new)| *old != new.as_ref().map(KeyerSceneKey::of));
        if changed {
            self.scene_epoch = self.scene_epoch.wrapping_add(1);
        }
    }

    /// Whether the transition's incoming tile contributes to the frame
    /// composed at `now`: an overlay with incoming weight > 0 whose source
    /// reads live (the same test `push_transition_tiles` applies). One
    /// wait-free `read_at`; `false` without an overlay.
    #[must_use]
    pub fn transition_incoming_drawn(&self, now: MediaTime) -> bool {
        let Some(mix) = self.mix_overlay.as_ref() else {
            return false;
        };
        if !self.transition_background {
            // A key-only transition draws no incoming picture.
            return false;
        }
        let weight = mix.incoming_weight();
        if weight.is_nan() || weight <= 0.0 {
            return false;
        }
        self.stores.get(&mix.source).is_some_and(|store| {
            let read = store.read_at(now);
            read.state().is_live() && read.frame().is_some()
        })
    }

    /// The cumulative number of times the per-tick resolve **scratch pool** has
    /// reserved backing capacity (grown), across the lifetime of this drive.
    ///
    /// This is the pool's allocation odometer: it bumps on the first compose (the
    /// one-time warm-up that sizes the pool to the layout) and again only if a
    /// later layout swap grows the cell count past the high-water mark. In steady
    /// state — a stable layout composed for any number of ticks — it does **not**
    /// advance, which is exactly the per-tick-allocation gate (CLAUDE.md safety
    /// rule §5): the count is bounded by the layout-geometry changes, never by the
    /// tick count. Exposed for the allocation-count test and for telemetry.
    #[must_use]
    pub fn scratch_reservations(&self) -> u64 {
        self.scratch.borrow().reservations
    }

    /// Cell store reads (including empty reads) for the most recent compose
    /// attempt. Excludes keyers, transitions and any adopted earlier job.
    #[must_use]
    pub fn cell_store_reads(&self) -> usize {
        self.scratch.borrow().observations.len()
    }

    /// Attach the cell ids (in `layout.cells` order) so cells can be addressed by
    /// id for a live re-point ([`CompositorDrive::rebind_cell`]).
    ///
    /// `ids[i]` is the id of `layout.cells[i]` (or [`None`] for an unnamed cell,
    /// which is then not re-pointable). The shared [`Layout`] type carries no
    /// per-cell id, so the drive holds this id → index map alongside it; the
    /// caller (which solved the layout from a config that *does* carry cell ids)
    /// supplies the parallel id list. Ids beyond the cell count are ignored;
    /// builder form for ergonomic construction.
    #[must_use]
    pub fn with_cell_ids(mut self, ids: Vec<Option<String>>) -> Self {
        self.set_cell_ids(ids);
        self
    }

    /// Set (or replace) the cell-id → index map from `ids` (in `layout.cells`
    /// order). See [`CompositorDrive::with_cell_ids`].
    pub fn set_cell_ids(&mut self, ids: Vec<Option<String>>) {
        self.cell_index.clear();
        for (index, id) in ids.into_iter().enumerate() {
            if index >= self.layout.cells.len() {
                break;
            }
            if let Some(id) = id {
                self.cell_index.insert(id, index);
            }
        }
    }

    /// Attach the per-cell **failover-slate policy** (`on_loss`), in `layout.cells`
    /// order — `slates[i]` is the policy for `layout.cells[i]` (ADR-0027 /
    /// ADR-0030). A down cell then composites the slate its policy selects
    /// (`Bars` → SMPTE bars, `NoSignal` → the signal-lost card, `Black` → black),
    /// built once and reused per tick.
    ///
    /// Builder form for ergonomic construction. **Omitting this** (or passing an
    /// empty list) keeps the prior behaviour: every down cell shows the
    /// caller-provided `nosignal_card`, byte-identical to before. A `slates`
    /// shorter than the cell count leaves the trailing cells on the default card;
    /// entries beyond the cell count are ignored.
    #[must_use]
    pub fn with_cell_slates(mut self, slates: Vec<FailoverSlate>) -> Self {
        self.set_cell_slates(slates);
        self
    }

    /// Set (or replace) the per-cell failover-slate policy from `slates` (in
    /// `layout.cells` order). See [`CompositorDrive::with_cell_slates`].
    pub fn set_cell_slates(&mut self, mut slates: Vec<FailoverSlate>) {
        slates.truncate(self.layout.cells.len());
        self.cell_slates = slates;
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
    }

    /// The cumulative number of distinct failover-slate **images built** so far.
    ///
    /// Each distinct [`FailoverSlate`] policy in use builds its canvas-size slate
    /// image **once** (lazily, on first compose) and reuses it every tick, so this
    /// odometer is bounded by the number of distinct policies (≤ 3), **never** by
    /// the tick count — exactly the no-per-tick-slate-allocation gate (invariant
    /// #1, CLAUDE.md safety rule §5). Exposed for the build-once test and
    /// telemetry.
    #[must_use]
    pub fn slate_builds(&self) -> u64 {
        self.slate_cache.borrow().builds
    }

    /// A counter that changes whenever a cell's binding may have changed.
    #[must_use]
    pub const fn layout_generation(&self) -> u64 {
        self.layout_generation
    }

    /// The source id currently bound to the cell named `cell_id`, if that cell is
    /// addressable and bound. Reflects any [`CompositorDrive::rebind_cell`] applied
    /// so far (introspection / control-plane echo).
    #[must_use]
    pub fn effective_cell_source(&self, cell_id: &str) -> Option<String> {
        let index = *self.cell_index.get(cell_id)?;
        self.layout.cells.get(index).and_then(|c| c.source.clone())
    }

    /// The scene epoch (issue #415): bumped by every change to what a
    /// composite draws other than source frame contents. Test seam.
    #[doc(hidden)]
    #[must_use]
    pub const fn scene_epoch(&self) -> u64 {
        self.scene_epoch
    }

    /// Replace the compositor backend the per-tick composite dispatches through.
    ///
    /// A run that prefers the GPU passes
    /// [`RunBackend::select(Some(target))`](RunBackend::select), where `target`
    /// is the load-aware admission decision (the device the placement engine
    /// chose, or `GpuTarget::none()` for the default adapter): the GPU is used if
    /// an adapter initializes, else it transparently falls back to the CPU
    /// reference (invariant #1 — a missing/failed GPU never stalls or crashes the
    /// run). The default backend is the CPU reference, so callers that never call
    /// this keep the prior behaviour exactly.
    ///
    /// The backend's GPU readback deadline is bounded by the canvas cadence
    /// here (and again on every [`CompositorDrive::set_layout`]): `min(10 ms,
    /// period / 2)` (issue #395).
    #[must_use]
    pub fn with_backend(mut self, backend: RunBackend) -> Self {
        self.backend = backend;
        self.backend
            .set_frame_period(frame_period(self.layout.canvas.cadence()));
        self
    }

    /// The kind of compositor backend this drive composites through
    /// ([`RunBackendKind::Cpu`] or, under `wgpu` with a live adapter,
    /// `RunBackendKind::Gpu`). For telemetry / introspection.
    #[must_use]
    pub const fn backend_kind(&self) -> RunBackendKind {
        self.backend.kind()
    }

    /// The active layout.
    #[must_use]
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Hot-swap the active layout (a Class-1/Class-2 reconfiguration applies it
    /// at a frame boundary — i.e. between ticks).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidLayout`] if the new layout fails validation; the
    /// existing layout is retained on error so the loop never adopts a bad one.
    pub fn set_layout(&mut self, layout: Arc<Layout>) -> Result<()> {
        layout
            .validate()
            .map_err(|e| Error::InvalidLayout(e.to_string()))?;
        self.backend
            .set_frame_period(frame_period(layout.canvas.cadence()));
        self.draw_order = draw_order(&layout);
        self.layout = layout;
        self.layout_generation = self.layout_generation.wrapping_add(1);
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
        Ok(())
    }

    /// Register or replace a source's frame store.
    pub fn insert_store(&mut self, source_id: impl Into<String>, store: Arc<TileStore<T>>) {
        self.stores.insert(source_id.into(), store);
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
        self.stores_generation = self.stores_generation.wrapping_add(1);
    }

    /// The registered store set's generation: changes exactly when
    /// [`Self::insert_store`] or [`Self::remove_store`] ran.
    #[must_use]
    pub const fn stores_generation(&self) -> u64 {
        self.stores_generation
    }

    /// The registered per-source stores, keyed by source id.
    #[must_use]
    pub const fn stores(&self) -> &HashMap<String, Arc<TileStore<T>>> {
        &self.stores
    }

    /// The registered frame store for `source_id`, if any.
    ///
    /// Used by the live-apply drain (ADR-W018) to **reuse** an existing store on
    /// an edit-by-id upsert, so the bound tile holds last-good through a
    /// producer swap instead of flashing the slate.
    #[must_use]
    pub fn store(&self, source_id: &str) -> Option<&Arc<TileStore<T>>> {
        self.stores.get(source_id)
    }

    /// Unregister a source's frame store (live remove, ADR-W018), returning
    /// whether a store was registered under that id.
    ///
    /// Cells still bound to the id composite their **failover slate** from the
    /// next [`CompositorDrive::compose`] tick (a missing store is the honest
    /// `NoSignal` path in `sample_cell`), and a subsequent
    /// [`CompositorDrive::rebind_cell`] to the id is a held error — never a
    /// panic, never a stall (invariants #1/#2). O(1) map removal at the frame
    /// boundary; the producer teardown happens off the clock thread.
    pub fn remove_store(&mut self, source_id: &str) -> bool {
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
        self.stores_generation = self.stores_generation.wrapping_add(1);
        self.stores.remove(source_id).is_some()
    }

    /// Re-point the cell named `cell_id` to sample source `source_id`, **LIVE** —
    /// the O(1) crosspoint re-point (RT-6 / ADR-0034, instant VIDEO→cell switch).
    ///
    /// This is a pure source re-point: only which store the cell samples changes,
    /// the cell's geometry/placement is untouched, so it **skips
    /// `solve_layout`/`validate`** entirely. The next [`CompositorDrive::compose`]
    /// tick draws the new source — applied at the frame boundary by the engine's
    /// per-tick control hook, never blocking the output clock (invariant #1: this
    /// is a binding mutation, not a wait on the new source). The compositor scales
    /// the new source into the cell at composite time, so a source of any
    /// geometry composites correctly (scale-at-composite — no clip/smear).
    ///
    /// The target `source_id` must have a registered [`TileStore`] (a declared,
    /// decoding-or-primed source); the cell id must be addressable (supplied via
    /// [`CompositorDrive::with_cell_ids`]). Either being absent is an honest
    /// [`Error::Rebind`] and the prior binding is **held** unchanged — never a
    /// panic, never a silent mis-route.
    ///
    /// # Errors
    ///
    /// [`Error::Rebind`] if `cell_id` is unknown, has no addressable index, or
    /// `source_id` has no registered store.
    pub fn rebind_cell(&mut self, cell_id: &str, source_id: &str) -> Result<()> {
        let Some(&index) = self.cell_index.get(cell_id) else {
            return Err(Error::Rebind(format!("unknown cell id {cell_id:?}")));
        };
        if !self.stores.contains_key(source_id) {
            return Err(Error::Rebind(format!(
                "cell {cell_id:?}: target source {source_id:?} has no registered store"
            )));
        }
        // Mutate ONLY the bound source of the addressed cell, in place. This is a
        // copy-on-write of the small `Layout`/cell vector when the `Arc` is
        // shared (it is not on the hot loop — `compose` borrows, never clones the
        // `Arc`), and crucially it does NOT call `solve_layout` (which re-derives
        // every cell from the config and allocates) nor `validate` (geometry is
        // unchanged on a pure source re-point). The data-plane read in
        // `sample_cell` then samples the new store on the next tick.
        let layout = Arc::make_mut(&mut self.layout);
        let Some(cell) = layout.cells.get_mut(index) else {
            // The id map and layout disagree (cell removed without updating ids):
            // hold rather than panic.
            return Err(Error::Rebind(format!(
                "cell {cell_id:?}: index {index} is out of range"
            )));
        };
        cell.source = Some(source_id.to_owned());
        self.layout_generation = self.layout_generation.wrapping_add(1);
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
        Ok(())
    }
}

impl<T> CompositorDrive<T> {
    /// Sample every cell-bound source's state as of `now`, without blocking.
    ///
    /// Pure read of the lock-free stores; used for telemetry and the
    /// degradation signal independently of producing a frame.
    ///
    /// Classifies each tile on the **latched** frame — the one the compositor
    /// actually draws at `now` via
    /// [`read_at`](multiview_framestore::TileStore::read_at) — by calling
    /// [`state_at`](multiview_framestore::TileStore::state_at), **not**
    /// producer-liveness [`state`](multiview_framestore::TileStore::state). The two
    /// diverge for an ahead-decoding source: a future-stamped newest frame makes
    /// `state` report `LIVE` while the on-screen picture has frozen and aged, so
    /// telemetry/degradation must follow the drawn picture (`state_at`) to match
    /// what [`compose`](CompositorDrive::compose) renders this tick.
    #[must_use]
    pub fn sample_states(&self, now: MediaTime) -> HashMap<String, SourceState> {
        let mut states = HashMap::new();
        for cell in &self.layout.cells {
            if let Some(source) = &cell.source {
                if let Some(store) = self.stores.get(source) {
                    states.insert(source.clone(), store.state_at(now));
                }
            }
        }
        states
    }
}

impl CompositorDrive<Nv12Image> {
    /// Select how the AUTO overlay is drawn (ADR-0112). A DIP colour is coded
    /// into the canvas colour space once, as a 2x2 solid the compositor scales
    /// to the full canvas, and reused for every tick of every dip through that
    /// colour: a tick allocates nothing here, only a colour change does.
    ///
    /// # Errors
    /// [`Error::Canvas`] if the colour cannot be coded for this canvas; the
    /// style is then left unchanged.
    pub fn set_transition_style(&mut self, style: TransitionStyle) -> Result<()> {
        let fill_color = match style {
            TransitionStyle::Dip { color, .. } => Some(color),
            TransitionStyle::Wipe { border_color, .. } => border_color,
            TransitionStyle::Mix => None,
        };
        if let Some(color) = fill_color {
            if self.transition_fill.as_ref().map(|(c, _)| *c) != Some(color) {
                let fill = Nv12Image::solid_rgb(2, 2, color.r, color.g, color.b, self.canvas_color)
                    .map_err(|e| Error::Canvas(e.to_string()))?;
                // The linear colour a key-changing DIP merges through,
                // decoded once from the fill through the fixed front half.
                self.transition_colour = fill
                    .sample(0, 0)
                    .and_then(|(y, cb, cr)| {
                        multiview_compositor::pipeline::tile_yuv_to_canvas_linear(
                            y,
                            cb,
                            cr,
                            fill.color(),
                            self.canvas_color,
                        )
                        .ok()
                    })
                    .map_or(LinearRgba::opaque(0.0, 0.0, 0.0), |c| {
                        LinearRgba::opaque(c[0], c[1], c[2])
                    });
                self.transition_fill = Some((color, Arc::new(fill)));
                self.transition_fill_builds = self.transition_fill_builds.saturating_add(1);
            }
        }
        self.transition_style = style;
        self.scene_epoch = self.scene_epoch.wrapping_add(1);
        if let Some(mix) = self.mix_overlay.as_mut() {
            mix.style = style;
        }
        Ok(())
    }

    /// Produce exactly one composited frame for `tick` (invariant #1).
    ///
    /// Samples each cell's source store at `tick.pts` (last-good / `NoSignal`
    /// card), maps cells to canvas pixels, and runs the configured compositor
    /// backend (CPU reference by default; GPU-with-CPU-fallback when a run
    /// prefers the GPU). **Never blocks and never awaits an input.** A tile with no
    /// usable frame contributes the `NoSignal` slate, so the canvas is always
    /// valid and on time.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Canvas`] only for a structurally impossible canvas the
    /// compositor rejects (e.g. odd dimensions), and
    /// [`Error::ComposeDeadline`] when a GPU backend's readback missed its
    /// per-frame deadline (or an earlier one is still outstanding): the
    /// runtime then repeats last-good under this tick (issue #395). Input
    /// health is *never* an error: a dead source yields its held frame or the
    /// slate, not a failure.
    pub fn compose(&self, tick: Tick) -> Result<CompositedFrame> {
        self.compose_with(tick, &self.backend)
    }

    /// Whether the GPU backend lost its device (issue #415): every frame
    /// since is composited on the CPU reference. `false` on the CPU backend.
    #[must_use]
    pub fn gpu_lost(&self) -> bool {
        self.backend.gpu_lost()
    }

    /// A bounded stand-in frame for `tick`: black at canvas size and tag,
    /// with the current source states. The runtime emits it when a GPU
    /// backend has no frame ready for the very first tick (there is no
    /// last-good to repeat yet, issue #415): building it is a memset, never a
    /// composite, so the first tick is as bounded as every other.
    ///
    /// # Errors
    ///
    /// [`Error::Canvas`] for a canvas the compositor rejects (odd / zero).
    pub fn placeholder_frame(&self, tick: Tick) -> Result<CompositedFrame> {
        let canvas = &self.layout.canvas;
        let tag = self.canvas_color.output_tag();
        let black_y = match tag.range {
            multiview_core::color::ColorRange::Full => 0,
            _ => 16,
        };
        let image = Nv12Image::solid(canvas.width, canvas.height, black_y, 128, 128, tag)
            .map_err(|e| Error::Canvas(e.to_string()))?;
        Ok(CompositedFrame {
            tick,
            canvas: Arc::new(image),
            source_states: self.sample_states(tick.pts),
            source_times: HashMap::new(),
            source_pictures: SourcePictures::default(),
            repeat: true,
            mix: None,
            drawn: Drawn::default(),
        })
    }

    /// The identity of what the next composite draws apart from the source
    /// frames' contents: the scene epoch plus the transition step (issue #415
    /// review MC-1).
    fn scene_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.scene_epoch.hash(&mut h);
        if let Some(mix) = &self.mix_overlay {
            mix.source.hash(&mut h);
            mix.elapsed.hash(&mut h);
            mix.duration.hash(&mut h);
            mix.start.hash(&mut h);
        }
        h.finish()
    }

    fn compose_with(&self, tick: Tick, backend: &RunBackend) -> Result<CompositedFrame> {
        let now = tick.pts;
        let canvas = &self.layout.canvas;

        // The per-tick resolve scratch comes from the pool (cleared-and-reused),
        // not freshly allocated this tick (CLAUDE.md safety rule §5). The pool is
        // single-threaded (this is the one output-clock thread) and the borrow is
        // released before this method returns, so it never crosses an `.await` and
        // never stalls the clock (invariant #1).
        let mut scratch = self.scratch.borrow_mut();
        let cell_count = self.layout.cells.len();
        // A transition adds at most two full-canvas tiles (the DIP colour and
        // the incoming picture, or the WIPE incoming picture and its border
        // band) and a stinger one more (its clip); the keyer slots are always
        // reserved (ADR-0113), so the pool never grows when a keyer goes on
        // air.
        scratch.begin(cell_count + self.overlay_tiles() + KEYER_TILES);
        let ComposeScratch {
            held,
            placements,
            observations,
            ..
        } = &mut *scratch;

        let (scenes, cell_member) = self.scene_groups(now);
        let mut shown = self.place_cells(
            now,
            group_of(cell_member, scenes.as_ref()),
            observations,
            held,
            placements,
        );
        // The AUTO dissolve's incoming picture: one full-canvas tile on top, in
        // this same pass. A missing frame is skipped (the outgoing picture shows
        // through), never a slate blended into Program.
        let incoming = self.push_transition(scenes.as_ref(), now, canvas, held, placements);
        if let (Some(drew), Some(mix)) = (incoming, &self.mix_overlay) {
            if drew {
                shown.drawn.add(&mix.source);
            } else {
                shown.drawn.lost(&mix.source);
            }
        }
        // Keyers above the transition (ADR-0113 §3, render lists 3 and 4):
        // the USKs belong to the M/E scene, so the stinger clip, which is part
        // of the M/E transition (ADR-0112 §5), rolls over them and below the
        // downstream keyers.
        let merge = scenes.as_ref().map(|(merge, _)| *merge);
        shown.drawn.keyers |= self.push_keyer_tiles(held, placements, merge, KeyerFamily::Usk);
        let clip = self.push_stinger_clip(now, canvas.width, canvas.height, held, placements);
        if let Some(store) = self.stinger_clip.as_deref() {
            if clip {
                shown.drawn.add(store.id());
            } else {
                shown.drawn.lost(store.id());
            }
        }
        shown.drawn.keyers |= self.push_keyer_tiles(held, placements, merge, KeyerFamily::Dsk);
        shown.drawn.keyers_missing = self.keyer_health.missing;
        shown.drawn.keyers_lost = self.keyer_health.lost;

        // Hand the compositor the held images as owned `Arc`s plus each cell's
        // DESTINATION rect (no pixel copy): a GPU backend composites the frame
        // on its own worker thread while the clock waits for it at most a
        // bounded time (issue #415), so the job must own what it reads. The
        // compositor scales each source into its cell at composite time
        // (scale-at-composite, RT-6 / ADR-0034 / inv #6): a source decoded at
        // any geometry composites correctly into the cell; when it already
        // matches the cell size (the steady state) the scale is a no-op and
        // the result is byte-for-byte the prior 1:1 placement. The cell's
        // per-tile opacity drives the premultiplied linear-light `over` blend.
        let job = Arc::new(FrameJob {
            canvas_w: canvas.width,
            canvas_h: canvas.height,
            canvas: self.canvas_color,
            background: self.background,
            tiles: placements
                .iter()
                .filter_map(|p| shared_tile(p, held))
                .collect(),
            scene: self.scene_key(),
            // Only a GPU backend can hand back an earlier job's pixels (its
            // CPU fallback adopts a late result): it needs that job's source
            // metadata. The CPU backend composites this job inline.
            meta: self.backend.is_offclock().then(|| {
                shown.mix = self
                    .mix_overlay
                    .clone()
                    .filter(|_| self.transition_background);
                JobMeta(Arc::new(shown.clone()))
            }),
        });

        // The job now owns the images. Release pooled refs even on deadline
        // errors; an off-clock worker can still finish with its own handles.
        held.clear();
        let reusable = !backend.is_offclock() && self.mix_overlay.is_none();
        if let Some(canvas) = scratch
            .previous
            .lookup(&job, self.scene_epoch, tick.index, reusable)
        {
            return Ok(CompositedFrame {
                tick,
                canvas,
                source_states: shown.source_states,
                source_times: shown.source_times,
                source_pictures: shown.source_pictures,
                repeat: false,
                mix: None,
                drawn: shown.drawn,
            });
        }
        drop(scratch);

        // Dispatch the composite through the selected backend (CPU reference by
        // default, inline; GPU off the clock thread with a CPU fallback). The
        // call never blocks on an input or a client, and every GPU wait is
        // bounded: a frame not ready in time is `Error::ComposeDeadline`,
        // which the runtime turns into a counted last-good repeat of this
        // tick (issues #395, #415). Any other failure becomes `Error::Canvas`.
        let output = backend.composite_job(&job).map_err(|e| match e {
            multiview_compositor::Error::GpuDeadline(why) => Error::ComposeDeadline(why),
            other => Error::Canvas(other.to_string()),
        })?;
        let mix = self.resolve_mix(&output, &mut shown)?;
        let canvas = Arc::new(output.image);
        if reusable {
            self.scratch.borrow_mut().previous.remember(&canvas);
        }

        Ok(CompositedFrame {
            tick,
            canvas,
            source_states: shown.source_states,
            source_times: shown.source_times,
            source_pictures: shown.source_pictures,
            repeat: false,
            mix,
            drawn: shown.drawn,
        })
    }

    /// Sample every cell's picture and place it, in drawing order. Returns what
    /// each bound source showed: the frame's own output, so it is made anew each
    /// tick and is not scratch.
    fn place_cells(
        &self,
        now: MediaTime,
        group: Option<(SceneMember, SceneMerge)>,
        observations: &mut HashMap<usize, CellObservation>,
        held: &mut Vec<Arc<Nv12Image>>,
        placements: &mut Vec<Placement>,
    ) -> FrameMeta {
        let mut shown = FrameMeta::default();
        let mut source_pictures = HashMap::new();
        for &i in &self.draw_order {
            let Some(cell) = self.layout.cells.get(i) else {
                continue;
            };
            let sample = self.sample_cell(cell, now, observations, held);
            if let Some(source) = &cell.source {
                sample.record(source, &mut shown.source_states, &mut shown.source_times);
                // Its own picture, placed with a weight: a slate (no frame)
                // or an opacity-0 cell shows nothing of the source.
                if cell.opacity > 0.0 {
                    if sample.image_index.is_some() {
                        shown.drawn.add(source);
                    } else {
                        shown.drawn.lost(source);
                    }
                }
                if !source_pictures.contains_key(source) {
                    let picture = sample.image_index.and_then(|index| held.get(index));
                    source_pictures.insert(source.clone(), picture.cloned());
                }
            }
            let (dst_x, dst_y, dst_w, dst_h) =
                cell_dst_rect(cell, self.layout.canvas.width, self.layout.canvas.height);
            let image_index = sample.image_index.unwrap_or_else(|| {
                let index = held.len();
                held.push(self.slate_for_cell(i));
                index
            });
            placements.push(Placement {
                image_index,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                opacity: cell.opacity,
                mask: None,
                key: None,
                group,
            });
        }
        shown.source_pictures = Arc::new(source_pictures);
        shown
    }

    fn resolve_mix(
        &self,
        output: &multiview_compositor::offclock::JobOutput,
        shown: &mut FrameMeta,
    ) -> Result<Option<MixOverlay>> {
        // An adopted late result is the picture of an EARLIER job of the same
        // scene: report that job's source states, times and transition step
        // with it (issue #415 review MC-R2-1), never this tick's.
        // A key-only transition is no background crossfade (Program audio
        // stays on the outgoing source).
        let mut mix = self
            .mix_overlay
            .clone()
            .filter(|_| self.transition_background);
        if let Some(adopted) = &output.adopted {
            let meta = adopted
                .as_ref()
                .and_then(|m| m.0.downcast_ref::<FrameMeta>())
                .ok_or_else(|| {
                    Error::ComposeDeadline("adopted frame has no source metadata".to_owned())
                })?;
            shown.clone_from(meta);
            mix.clone_from(&meta.mix);
        }
        Ok(mix)
    }

    /// The transition tiles of this frame: grouped (K3) when a key changes,
    /// else lane `transitions`' tiles when the background moves, else none
    /// (a key-only transition draws no incoming picture).
    fn push_transition(
        &self,
        scenes: Option<&(SceneMerge, Option<Arc<Nv12Image>>)>,
        now: MediaTime,
        canvas: &multiview_core::layout::Canvas,
        held: &mut Vec<Arc<Nv12Image>>,
        placements: &mut Vec<Placement>,
    ) -> Option<bool> {
        // Whether the incoming picture was drawn (`Some(false)`: it should
        // contribute but has no fresh frame), `None` when it takes no part.
        let mix = self.mix_overlay.as_ref()?;
        let contributes = mix.incoming_weight() > 0.0;
        match scenes {
            Some((merge, Some(incoming))) => {
                self.push_grouped_incoming(mix, *merge, incoming, canvas, held, placements);
                contributes.then_some(true)
            }
            Some((_, None)) if self.transition_background => contributes.then_some(false),
            None if self.transition_background => {
                let drew = self.push_transition_tiles(
                    mix,
                    now,
                    canvas.width,
                    canvas.height,
                    held,
                    placements,
                );
                contributes.then_some(drew)
            }
            _ => None,
        }
    }

    /// A key-changing transition's incoming background (K3): one `In` tile
    /// at opacity 1 (the merge carries the weight, the DIP colour and the
    /// WIPE mask), then the WIPE border band over both scenes (`over` is
    /// linear in what lies beneath, so this equals the band over the merge).
    fn push_grouped_incoming(
        &self,
        mix: &MixOverlay,
        merge: SceneMerge,
        incoming: &Arc<Nv12Image>,
        canvas: &multiview_core::layout::Canvas,
        held: &mut Vec<Arc<Nv12Image>>,
        placements: &mut Vec<Placement>,
    ) {
        held.push(Arc::clone(incoming));
        placements.push(Placement {
            image_index: held.len().saturating_sub(1),
            dst_x: 0,
            dst_y: 0,
            dst_w: canvas.width,
            dst_h: canvas.height,
            opacity: 1.0,
            mask: None,
            key: None,
            group: Some((SceneMember::In, merge)),
        });
        if let Some((fill, band)) = self.wipe_band(mix, true) {
            held.push(fill);
            placements.push(Placement {
                image_index: held.len().saturating_sub(1),
                dst_x: 0,
                dst_y: 0,
                dst_w: canvas.width,
                dst_h: canvas.height,
                opacity: 1.0,
                mask: Some(band),
                key: None,
                group: Some((SceneMember::Both, merge)),
            });
        }
    }

    /// The scene groups of this frame (K3, design note §3.2): a transition
    /// that changes the key set composes in groups. The merge, the fresh
    /// incoming picture (when the background changes and reads live), and
    /// the layout cells' member: `Out` with an incoming picture, else `Both`
    /// (a key-only transition, or a missing incoming frame that keeps the
    /// outgoing picture). Without a changing key everything stays `Top`
    /// (the single-accumulator path of lane `transitions`).
    #[allow(clippy::type_complexity)]
    // reason: a private (merge, incoming) pair plus the cells' member.
    fn scene_groups(
        &self,
        now: MediaTime,
    ) -> (
        Option<(SceneMerge, Option<Arc<Nv12Image>>)>,
        Option<SceneMember>,
    ) {
        let scenes = match &self.mix_overlay {
            Some(mix) if self.key_changing() => {
                let incoming = self
                    .transition_background
                    .then(|| self.fresh_incoming(mix, now))
                    .flatten();
                let merge = mix.scene_merge(self.transition_colour, self.transition_background);
                Some((merge, incoming))
            }
            _ => None,
        };
        let member = match &scenes {
            Some((_, Some(_))) => Some(SceneMember::Out),
            Some((_, None)) => Some(SceneMember::Both),
            None => None,
        };
        (scenes, member)
    }

    /// The transition's incoming frame when it reads live now (SW2-02: a
    /// held stale frame or a slate never enters Program). One wait-free read.
    fn fresh_incoming(&self, mix: &MixOverlay, now: MediaTime) -> Option<Arc<Nv12Image>> {
        self.stores.get(&mix.source).and_then(|store| {
            let read = store.read_at(now);
            match (read.state().is_live(), read.frame()) {
                (true, Some(frame)) => Some(Arc::clone(frame)),
                _ => None,
            }
        })
    }

    /// The WIPE border band's fill and mask at this step, if the style draws
    /// one and the incoming picture is fresh (review MED-03).
    fn wipe_band(&self, mix: &MixOverlay, fresh: bool) -> Option<(Arc<Nv12Image>, WipeMask)> {
        let TransitionStyle::Wipe {
            border_width,
            border_color: Some(color),
            ..
        } = mix.style
        else {
            return None;
        };
        if !(fresh && border_width > 0.0) {
            return None;
        }
        let edge = mix.wipe_mask()?;
        self.transition_fill
            .as_ref()
            .filter(|(c, _)| *c == color)
            .map(|(_, fill)| (Arc::clone(fill), edge.expanded(border_width)))
    }

    /// Push the AUTO transition's full-canvas tiles above the layout cells, in
    /// this same composite pass (ADR-0104 §3, ADR-0112): the DIP colour at its
    /// weight, then the incoming picture at its weight. A missing incoming
    /// frame is skipped (the outgoing picture shows through), never a slate.
    fn push_transition_tiles(
        &self,
        mix: &MixOverlay,
        now: MediaTime,
        width: u32,
        height: u32,
        held: &mut Vec<Arc<Nv12Image>>,
        placements: &mut Vec<Placement>,
    ) -> bool {
        let mut full_canvas = |image: Arc<Nv12Image>, opacity: f32, mask: Option<WipeMask>| {
            held.push(image);
            placements.push(Placement {
                image_index: held.len().saturating_sub(1),
                dst_x: 0,
                dst_y: 0,
                dst_w: width,
                dst_h: height,
                opacity,
                mask,
                key: None,
                group: None,
            });
        };
        // Only a fresh incoming frame is blended (SW2-02): a held stale frame
        // or a slate never fades into Program.
        let fresh = self.fresh_frame(&mix.source, now);
        let mut mask = None;
        let mut band = None;
        let incoming = match mix.style {
            TransitionStyle::Mix => mix.opacity(),
            TransitionStyle::Dip {
                color,
                switch_point,
            } => {
                let (dip, incoming) = multiview_core::switcher::kernel::dip_weights(
                    mix.elapsed,
                    mix.duration,
                    switch_point,
                );
                // The colour is drawn over the outgoing picture; at the
                // switch point it is opaque and the incoming one rises.
                if dip > 0.0 {
                    if let Some((_, fill)) =
                        self.transition_fill.as_ref().filter(|(c, _)| *c == color)
                    {
                        full_canvas(Arc::clone(fill), dip, None);
                    }
                }
                incoming
            }
            TransitionStyle::Wipe {
                shape,
                origin,
                reverse,
                softness,
                border_width,
                border_color,
            } => {
                let edge = WipeMask::new(
                    shape,
                    mix.opacity(),
                    width,
                    height,
                    origin,
                    reverse,
                    softness,
                    if border_color.is_some() {
                        border_width
                    } else {
                        0.0
                    },
                );
                // The border band (review MED-03): the colour drawn ABOVE the
                // incoming picture through its own intrinsic mask (the edge
                // grown by the border width, attenuated by the edge's own
                // coverage), so it never depends on the incoming alpha and is
                // soft on both sides. It is drawn only with a fresh incoming
                // frame: without one the wipe shows the outgoing picture,
                // never a colour fill.
                if let (Some(color), true, true) =
                    (border_color, border_width > 0.0, fresh.is_some())
                {
                    band = self
                        .transition_fill
                        .as_ref()
                        .filter(|(c, _)| *c == color)
                        .map(|(_, fill)| (Arc::clone(fill), edge.expanded(border_width)));
                }
                mask = Some(edge);
                1.0
            }
        };
        let mut drew = false;
        if incoming > 0.0 {
            if let Some(frame) = fresh {
                full_canvas(frame, incoming, mask);
                drew = true;
            }
        }
        if let Some((fill, band_mask)) = band {
            full_canvas(fill, 1.0, Some(band_mask));
        }
        drew
    }

    /// `source`'s frame at `now` if it is fresh (live), else `None`: never a
    /// held stale frame or a slate. Wait-free store read.
    fn fresh_frame(&self, source: &str, now: MediaTime) -> Option<Arc<Nv12Image>> {
        self.stores
            .get(source)
            .and_then(|store| Self::fresh_store_frame(store, now))
    }

    /// Full-canvas tiles drawn above the layout: two for a transition (a
    /// DIP colour or WIPE band plus the incoming picture), one for a stinger
    /// clip.
    fn overlay_tiles(&self) -> usize {
        2 * usize::from(self.mix_overlay.is_some()) + usize::from(self.stinger_clip.is_some())
    }

    /// The stinger clip (ADR-0112 §5): its fresh frame on top of the take,
    /// through its own alpha plane when it carries one (the compositor's
    /// per-pixel tile alpha), else opaque. A stale or missing frame is
    /// skipped: Program shows the take beneath, never a slate.
    fn push_stinger_clip(
        &self,
        now: MediaTime,
        width: u32,
        height: u32,
        held: &mut Vec<Arc<Nv12Image>>,
        placements: &mut Vec<Placement>,
    ) -> bool {
        if let Some(frame) = self
            .stinger_clip
            .as_deref()
            .and_then(|store| Self::fresh_store_frame(store, now))
        {
            held.push(frame);
            placements.push(Placement {
                image_index: held.len().saturating_sub(1),
                dst_x: 0,
                dst_y: 0,
                dst_w: width,
                dst_h: height,
                opacity: 1.0,
                mask: None,
                key: None,
                group: None,
            });
            return true;
        }
        false
    }

    /// Append one family's keyer tiles (fill, then its key) to the pooled
    /// scratch, in the ascending-z order the hook resolved. Called once for
    /// the USKs and once for the DSKs, so a stinger clip can sit between them.
    /// Refcount increments only; the capacity was reserved by `begin`
    /// (`KEYER_TILES`), so this never grows the pool. A zero or NaN weight
    /// contributes nothing.
    fn push_keyer_tiles(
        &self,
        held: &mut Vec<Arc<Nv12Image>>,
        placements: &mut Vec<Placement>,
        merge: Option<SceneMerge>,
        family: KeyerFamily,
    ) -> u32 {
        let mut drawn = 0_u32;
        for draw in self.keyers.iter().flatten() {
            if draw.family != family || draw.weight.is_nan() || draw.weight <= 0.0 {
                continue;
            }
            if draw.keyer < 32 {
                drawn |= 1 << draw.keyer;
            }
            held.push(Arc::clone(&draw.fill));
            let image_index = held.len().saturating_sub(1);
            let key_image = draw.key.as_ref().map(|key| {
                held.push(Arc::clone(key));
                held.len().saturating_sub(1)
            });
            placements.push(Placement {
                image_index,
                dst_x: draw.rect.x,
                dst_y: draw.rect.y,
                dst_w: draw.rect.w,
                dst_h: draw.rect.h,
                opacity: draw.weight,
                // A tied DSK's WIPE envelope (K3): the mask going on, its
                // complement going off, in canvas coordinates.
                mask: draw.wipe,
                key: Some(PlacedKey {
                    params: draw.params,
                    key_image,
                }),
                group: merge.and_then(|merge| {
                    let member = match draw.role {
                        DrawRole::Top => return None,
                        DrawRole::Both => SceneMember::Both,
                        DrawRole::Out => SceneMember::Out,
                        DrawRole::In => SceneMember::In,
                    };
                    Some((member, merge))
                }),
            });
        }
        drawn
    }

    /// A store's fresh frame at `now`, or `None` when it is not live.
    fn fresh_store_frame(store: &TileStore<Nv12Image>, now: MediaTime) -> Option<Arc<Nv12Image>> {
        let read = store.read_at(now);
        match (read.state().is_live(), read.frame()) {
            (true, Some(frame)) => Some(Arc::clone(frame)),
            _ => None,
        }
    }

    /// One nearest-not-after selection per physical store per job. The store
    /// map is immutably borrowed throughout compose, so addresses are unique
    /// and stable within this pass. Never dereference or reuse across ticks.
    fn sample_cell(
        &self,
        cell: &multiview_core::layout::Cell,
        now: MediaTime,
        observations: &mut HashMap<usize, CellObservation>,
        held: &mut Vec<Arc<Nv12Image>>,
    ) -> CellObservation {
        let Some(store) = cell.source.as_ref().and_then(|id| self.stores.get(id)) else {
            return CellObservation {
                image_index: None,
                state: SourceState::NoSignal,
                time: None,
            };
        };
        *observations
            .entry(Arc::as_ptr(store).addr())
            .or_insert_with(|| {
                let (read, source_time) = store.read_at_with_source_time(now);
                let image_index = read.frame().map(|image| {
                    let index = held.len();
                    held.push(Arc::clone(image));
                    index
                });
                CellObservation {
                    image_index,
                    state: read.state(),
                    time: image_index.and(source_time),
                }
            })
    }

    /// The slate image a **down** cell at `index` composites.
    ///
    /// Resolves the cell's per-cell [`FailoverSlate`] policy (`cell_slates[index]`)
    /// to its canvas-size slate image, **built once** and cached
    /// (`slate_cache`) — reused every tick (invariant #1: no per-tick slate
    /// allocation on the output clock). The slate is scaled-at-composite into the
    /// cell rect downstream (RT-6), exactly like the held source frame.
    ///
    /// When the cell has **no** per-cell policy (the default / back-compat path —
    /// `cell_slates` empty or shorter than `index`), returns the caller-provided
    /// `nosignal_card`, byte-identical to the prior behaviour. A slate that fails
    /// to build (a structurally impossible canvas the compositor rejects) also
    /// falls back to `nosignal_card` rather than stalling the clock.
    fn slate_for_cell(&self, index: usize) -> Arc<Nv12Image> {
        let Some(&policy) = self.cell_slates.get(index) else {
            return Arc::clone(&self.nosignal_card);
        };
        let mut cache = self.slate_cache.borrow_mut();
        if let Some(image) = cache.images.get(&policy) {
            return Arc::clone(image);
        }
        // First use of this policy: build its canvas-size image once and cache it.
        let canvas = &self.layout.canvas;
        match failover_slate_image(policy, canvas.width, canvas.height, self.canvas_color) {
            Ok(image) => {
                let image = Arc::new(image);
                cache.images.insert(policy, Arc::clone(&image));
                cache.builds = cache.builds.saturating_add(1);
                image
            }
            // A policy whose slate cannot be built on this canvas falls back to
            // the default card — the output clock never stalls (invariant #1).
            Err(_) => Arc::clone(&self.nosignal_card),
        }
    }
}

/// The per-policy failover-slate **image cache** + build odometer for one drive.
///
/// Each distinct [`FailoverSlate`] policy in use builds its canvas-size slate
/// image **once** (lazily) and reuses it every tick; `builds` is the cumulative
/// build count (bounded by the number of distinct policies, ≤ 3, **never** the
/// tick count — invariant #1, CLAUDE.md safety rule §5). Held behind a
/// [`RefCell`] inside [`CompositorDrive`] and touched only by the single-threaded
/// [`CompositorDrive::compose`] (the output clock), so it is never contended and
/// the borrow never crosses an `.await`.
#[derive(Default)]
struct SlateCache {
    /// The built slate image per policy (built once, reused per tick).
    images: HashMap<FailoverSlate, Arc<Nv12Image>>,
    /// Cumulative count of slate-image builds (the no-per-tick-allocation gate's
    /// odometer).
    builds: u64,
}

/// Internal: a keyer placement's key block, referencing the key picture in
/// the `held` vec.
#[derive(Clone, Copy)]
struct PlacedKey {
    params: KeyerParams,
    key_image: Option<usize>,
}

/// The scene group of a layout cell this tick (K3): `member` while a
/// key-changing transition runs, else none.
fn group_of(
    member: Option<SceneMember>,
    scenes: Option<&(SceneMerge, Option<Arc<Nv12Image>>)>,
) -> Option<(SceneMember, SceneMerge)> {
    Some((member?, scenes?.0))
}

/// Internal: a resolved tile placement referencing an entry in the `held` vec.
#[derive(Clone, Copy)]
struct Placement {
    image_index: usize,
    dst_x: u32,
    dst_y: u32,
    /// The cell's pixel width on the canvas (the destination the source scales
    /// into; scale-at-composite).
    dst_w: u32,
    /// The cell's pixel height on the canvas.
    dst_h: u32,
    /// The cell's per-tile opacity (straight alpha), carried to the compositor.
    opacity: f32,
    /// A wipe mask for a transition tile (ADR-0112 §3); `None` for a cell.
    mask: Option<WipeMask>,
    /// A keyer's key block (ADR-0113 §3); `None` for an ordinary tile.
    key: Option<PlacedKey>,
    /// The scene group of a key-changing transition (K3); `None` is `Top`.
    group: Option<(SceneMember, SceneMerge)>,
}

/// Whether two keyer draws draw the same scene (issue #415): the same keyer,
/// rectangle, weight, parameters and key presence. The fill and key frames
/// themselves are source content, as a cell's frame is.
fn same_keyer_scene(a: Option<&KeyerDraw>, b: Option<&KeyerDraw>) -> bool {
    a.map(KeyerSceneKey::of) == b.map(KeyerSceneKey::of)
}

/// What of a keyer draw changes the composed scene (issue #415 epoch): all
/// but the fill and key frame contents, which are source content. `Copy`, so
/// a before/after comparison allocates nothing.
/// Floats compare by bits, so a NaN parameter never reads as a change on
/// every tick.
#[derive(Clone, Copy, PartialEq, Eq)]
struct KeyerSceneKey {
    keyer: u8,
    rect: KeyerFly,
    weight_bits: u32,
    /// `KeyKind` as (kind tag, clip bits, gain bits, chroma reference).
    kind: (u8, u32, u32, [u8; 3]),
    invert: bool,
    mask: Option<multiview_compositor::key::KeyMask>,
    has_key: bool,
    /// The scene role (K3) and whether a WIPE envelope (and which side) is
    /// drawn; the mask itself follows the transition step in `scene_key`.
    role: DrawRole,
    wipe: Option<bool>,
}

impl KeyerSceneKey {
    fn of(d: &KeyerDraw) -> Self {
        let kind = match d.params.kind {
            multiview_compositor::key::KeyKind::Luma { clip, gain } => {
                (1, clip.to_bits(), gain.to_bits(), [0; 3])
            }
            multiview_compositor::key::KeyKind::Chroma {
                reference,
                clip,
                gain,
            } => (2, clip.to_bits(), gain.to_bits(), reference),
            _ => (0, 0, 0, [0; 3]),
        };
        Self {
            keyer: d.keyer,
            rect: d.rect,
            weight_bits: d.weight.to_bits(),
            kind,
            invert: d.params.invert,
            mask: d.params.mask,
            has_key: d.key.is_some(),
            role: d.role,
            wipe: d.wipe.map(|m| m.complement),
        }
    }
}

/// The owned compositor tile for one placement: `Arc` clones of its
/// pictures in `held` (no pixel copy). A transition tile carries its wipe
/// mask (ADR-0112 §3); a keyer tile carries its key block (ADR-0113 §3), so it
/// keeps its key on the CPU and the off-clock GPU path alike.
fn shared_tile(p: &Placement, held: &[Arc<Nv12Image>]) -> Option<SharedTile> {
    held.get(p.image_index).map(|img| SharedTile {
        image: Arc::clone(img),
        dst_x: p.dst_x,
        dst_y: p.dst_y,
        dst_w: p.dst_w,
        dst_h: p.dst_h,
        opacity: p.opacity,
        mask: p.mask,
        key: p.key.map(|placed| shared_key(placed, held)),
        group: match p.group {
            Some((member, merge)) => TileGroup::Scene { member, merge },
            None => TileGroup::Top,
        },
    })
}

/// The owned key block of a keyer placement (ADR-0113 §3) for its
/// [`SharedTile`]: the key picture is an `Arc` clone of its entry in `held`
/// (no pixel copy), so a keyed tile keeps its key on every backend path. A
/// key picture missing from `held` degrades to a self key, never a panic.
fn shared_key(placed: PlacedKey, held: &[Arc<Nv12Image>]) -> SharedKey {
    SharedKey {
        kind: placed.params.kind,
        source: placed.key_image.and_then(|i| held.get(i)).map(Arc::clone),
        invert: placed.params.invert,
        mask: placed.params.mask,
    }
}

/// The per-tick resolve **scratch pool**: reusable buffers cleared-and-refilled
/// each tick instead of allocated and dropped on the output clock (CLAUDE.md
/// safety rule §5). Held behind a [`RefCell`] inside [`CompositorDrive`] and
/// touched only by the single-threaded [`CompositorDrive::compose`] (the output
/// clock), so it is never contended and the borrow never crosses an `.await`
/// (invariant #1: wait-free on the hot path).
///
/// `reservations` is the pool's allocation odometer: [`ComposeScratch::begin`]
/// bumps it whenever it must grow a backing store to fit the current cell count
/// (a one-time event per new high-water layout geometry), and leaves it untouched
/// when the existing capacity already fits — so in steady state composing any
/// number of ticks adds **zero** reservations. [`CompositorDrive::scratch_reservations`]
/// surfaces it for the allocation-count gate and telemetry.
#[derive(Default)]
struct ComposeScratch {
    previous: PreviousComposite,
    /// Keeps each sampled frame's `Arc` alive across the composite call.
    held: Vec<Arc<Nv12Image>>,
    /// The resolved tile placements (small `Copy` records).
    placements: Vec<Placement>,
    /// No owned surfaces; indices into this job's held images only.
    observations: HashMap<usize, CellObservation>,
    /// Cumulative count of backing-store reservations (pool growths) — the
    /// per-tick-allocation gate's odometer.
    reservations: u64,
}

/// One exact inline job. Never own an input or pin the prior output pool.
/// Canvas colour and linear background are immutable within a drive.
#[derive(Default)]
struct PreviousComposite {
    signature: Option<(u64, u32, u32)>,
    next_tick: Option<u64>,
    tiles: Vec<(std::num::NonZeroU64, [u32; 5])>,
    image: std::sync::Weak<Nv12Image>,
}

impl PreviousComposite {
    fn remember(&mut self, canvas: &Arc<Nv12Image>) {
        if self.signature.is_some() {
            self.image = Arc::downgrade(canvas);
        }
    }

    fn lookup(
        &mut self,
        job: &FrameJob,
        epoch: u64,
        tick: u64,
        eligible: bool,
    ) -> Option<Arc<Nv12Image>> {
        // Invalidate first: a failed dispatch or unsupported tile cannot leave
        // an older image associated with a partially rewritten key.
        let prior = std::mem::take(&mut self.image);
        let signature = (epoch, job.canvas_w, job.canvas_h);
        // Cadence repeats bypass composition. The first fresh tick after a
        // repeat or a seek must start a new canvas, even for a held source.
        let mut same = self.signature.take() == Some(signature)
            && self.next_tick == Some(tick)
            && self.tiles.len() == job.tiles.len();
        self.next_tick = tick.checked_add(1);
        if !eligible {
            return None;
        }
        for (i, tile) in job.tiles.iter().enumerate() {
            if tile.key.is_some() || tile.mask.is_some() || !matches!(tile.group, TileGroup::Top) {
                return None;
            }
            let key = (
                tile.image.publication_id()?,
                [
                    tile.dst_x,
                    tile.dst_y,
                    tile.dst_w,
                    tile.dst_h,
                    tile.opacity.to_bits(),
                ],
            );
            if let Some(old) = self.tiles.get_mut(i) {
                same &= *old == key;
                *old = key;
            } else {
                self.tiles.push(key);
            }
        }
        self.tiles.truncate(job.tiles.len());
        self.signature = Some(signature);
        if !same {
            return None;
        }
        self.image = prior;
        self.image.upgrade()
    }
}

fn draw_order(layout: &Layout) -> Vec<usize> {
    let mut indices: Vec<_> = (0..layout.cells.len()).collect();
    indices.sort_by_key(|&i| layout.cells.get(i).map_or(i32::MIN, |c| c.z));
    indices
}

#[derive(Clone, Copy)]
struct CellObservation {
    image_index: Option<usize>,
    state: SourceState,
    time: Option<multiview_framestore::tile::SourceFrameTime>,
}

impl CellObservation {
    // Physical reads are shared, but metadata remains keyed by logical source.
    fn record(
        self,
        source: &str,
        states: &mut HashMap<String, SourceState>,
        times: &mut HashMap<String, multiview_framestore::tile::SourceFrameTime>,
    ) {
        if states.contains_key(source) {
            return;
        }
        states.insert(source.to_owned(), self.state);
        if let Some(time) = self.time {
            times.insert(source.to_owned(), time);
        }
    }
}

impl ComposeScratch {
    /// Ready the pool for a tick that resolves `cell_count` cells: clear the
    /// reused buffers (keeping their capacity) and reserve **once** if the
    /// capacity does not already fit, bumping `reservations` only when it grows.
    ///
    /// Clearing keeps the allocation; the contents are fully overwritten each tick
    /// (the resolve loop refills images, placements and observations), so
    /// no stale data leaks — the composed output is byte-identical to a freshly
    /// allocated scratch (proven by the byte-identity gate).
    fn begin(&mut self, cell_count: usize) {
        self.held.clear();
        self.placements.clear();
        self.observations.clear();
        // One bounded reservation per new high-water cell count. `capacity()` only
        // grows, so once it covers the layout this is a no-op for every later tick
        // — the steady-state per-tick allocation is zero.
        // The vectors were just cleared (`len() == 0`), and `reserve(n)`
        // guarantees `capacity() >= len() + n`, so `reserve(cell_count)` is
        // the exact request. (Reserving `cell_count - capacity()` is a no-op
        // on a cleared non-empty-capacity vector and re-counted a growth on
        // every tick above the high-water mark.)
        let mut grew = false;
        if self.previous.tiles.capacity() < cell_count {
            self.previous
                .tiles
                .reserve(cell_count.saturating_sub(self.previous.tiles.len()));
            grew = true;
        }
        if self.held.capacity() < cell_count {
            self.held.reserve(cell_count);
            grew = true;
        }
        if self.placements.capacity() < cell_count {
            self.placements.reserve(cell_count);
            grew = true;
        }
        if self.observations.capacity() < cell_count {
            self.observations.reserve(cell_count);
            grew = true;
        }
        if grew {
            self.reservations = self.reservations.saturating_add(1);
        }
    }
}

/// The output frame period for `cadence` (zero for a degenerate cadence; the
/// backend then keeps its default readback deadline).
fn frame_period(cadence: multiview_core::time::Rational) -> std::time::Duration {
    std::time::Duration::from_nanos(u64::try_from(cadence.period_nanos()).unwrap_or(0))
}

/// Map a cell's normalized rectangle to a canvas **pixel rectangle**
/// `(dst_x, dst_y, dst_w, dst_h)`, saturating into range.
///
/// Both the origin and the far corner are floored to integer pixels and the size
/// is the difference (`right - left`, `bottom - top`), so adjacent cells whose
/// fractional edges meet (`a.x + a.w == b.x`) tile **exactly** — no gap and no
/// overlapping seam — and a full-canvas cell maps to the full canvas. The size is
/// what the compositor scales the cell's source into (scale-at-composite); when
/// the source is already decoded at this size the scale is a no-op (the prior
/// 1:1 placement, byte-for-byte).
fn cell_dst_rect(
    cell: &multiview_core::layout::Cell,
    canvas_w: u32,
    canvas_h: u32,
) -> (u32, u32, u32, u32) {
    let edge_px = |frac: f32, extent: u32| -> u32 {
        if !frac.is_finite() || frac <= 0.0 {
            return 0;
        }
        f64_floor_to_u32(f64::from(frac) * f64::from(extent), extent)
    };
    let left = edge_px(cell.x, canvas_w);
    let top = edge_px(cell.y, canvas_h);
    let right = edge_px(cell.x + cell.w, canvas_w);
    let bottom = edge_px(cell.y + cell.h, canvas_h);
    // `right >= left` and `bottom >= top` because the fractions are monotone and
    // floored identically; `saturating_sub` is defensive against a degenerate
    // non-finite edge that `edge_px` floored to 0.
    let dst_w = right.saturating_sub(left);
    let dst_h = bottom.saturating_sub(top);
    (left, top, dst_w, dst_h)
}

/// Floor a non-negative `f64` to a `u32`, clamped to `[0, max]`, with **no**
/// `as` cast (guardrail: `as_conversions` is denied).
///
/// `f64` integers up to `2^53` are exact, so for our pixel domain (`max <=
/// u32::MAX < 2^32`) the floored value is represented exactly. We recover the
/// integer with a branch-free binary search over `[0, max]`, comparing each
/// `u32` candidate (widened losslessly with `f64::from`) against `value` — total,
/// panic-free, and `as`-cast-free. Runs once per cell per tick (a handful of
/// cells), never per pixel.
fn f64_floor_to_u32(value: f64, max: u32) -> u32 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    if value >= f64::from(max) {
        return max;
    }
    // Largest `candidate` in `[0, max]` with `f64::from(candidate) <= value`.
    let mut lo: u32 = 0;
    let mut hi: u32 = max;
    while lo < hi {
        // `lo + (hi - lo + 1) / 2` rounds the midpoint up so the loop makes
        // progress toward `hi`; all arithmetic stays within `u32`.
        let mid = lo.saturating_add((hi - lo).saturating_add(1) / 2);
        if f64::from(mid) <= value {
            lo = mid;
        } else {
            hi = mid.saturating_sub(1);
        }
    }
    lo
}
