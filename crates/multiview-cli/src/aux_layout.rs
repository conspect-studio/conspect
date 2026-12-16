//! A routed layout's aux canvas (ADR-0108 slice 3, design §2.2-§2.4, §7).
//!
//! The `routing-aux` thread composes a stored layout's cells from the SAME
//! tile stores Program reads, at the Program tick's `pts` (`read_at`), into one
//! of four reusable canvas buffers. No decoder is opened and nothing is
//! scaled at decode: decode-once, use-many.
//!
//! **The integer path (§7).** The CPU reference compositor costs about 200 ms
//! per 720p frame and cannot run at cadence; the GPU path is gated on mda001.
//! So a routed layout is composed with pure integer arithmetic that mirrors
//! the reference compositor's geometry exactly:
//!
//! * cell rectangles: the drive's `cell_dst_rect` (floor of the normalised
//!   edges), so every cell covers the same pixels as on Program;
//! * scaling: the reference's nearest-neighbour `floor(d * src / dst)`;
//! * draw order: ascending `z`, stable in cell order;
//! * chroma: one Cb/Cr pair per 2x2 block, taken from the block's
//!   bottom-right pixel (the reference's last-writer rule);
//! * a cell with no picture shows its `on_loss` slate, built once at canvas
//!   size and scaled into the cell, exactly as the drive does;
//! * uncovered pixels take the canvas background, encoded once.
//!
//! Colour samples are copied, never converted: every ingest tile, generator
//! and slate carries the canvas tag (§2.4). The reference compositor's
//! linear-light round trip of the same samples is within one code value, so a
//! routed layout and the same layout on a CPU Program differ by at most one
//! code value per sample, with identical geometry (pinned by the tests below).
//!
//! What the integer path cannot draw honestly, it does not fake:
//! a cell with opacity below 1 is refused when the take is planned (control
//! plane); a tile that carries an alpha plane, or whose colour tag differs
//! from the canvas, is drawn as that cell's slate and counted, never shown
//! opaque or mislabelled (invariant #8).

use std::collections::HashMap;
use std::sync::Arc;

use multiview_compositor::pipeline::{CanvasColor, Nv12Image};
use multiview_config::FailoverSlate;
use multiview_core::color::ColorInfo;
use multiview_core::time::MediaTime;
use multiview_core::traits::SourceState;

use crate::routing_aux::StoreLookup;

/// Reusable canvas buffers per routed layout; with none free the bus holds.
pub const LAYOUT_RING_BUFFERS: usize = 4;

pub use multiview_control::output_routing::RoutedLayout;

/// The output canvas a layout composes onto.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutCanvasSpec {
    /// Width in pixels (even).
    pub width: u32,
    /// Height in pixels (even).
    pub height: u32,
    /// The canvas colour (slates are built in it; its output tag is the tag
    /// every drawn tile must carry).
    pub color: CanvasColor,
    /// The background `(Y, Cb, Cr)` code values (the canvas background,
    /// encoded once).
    pub background: [u8; 3],
}

impl LayoutCanvasSpec {
    /// The output tag.
    #[must_use]
    pub fn tag(&self) -> ColorInfo {
        self.color.output_tag()
    }
}

/// One cell's precomputed placement.
#[derive(Debug, Clone)]
struct CellPlan {
    /// Original solved index before stable z ordering.
    index: usize,
    source: Option<Arc<str>>,
    slate: FailoverSlate,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl CellPlan {
    fn box_resize(&self, frame: &Nv12Image, spec: LayoutCanvasSpec) -> bool {
        (self.w, self.h) != (frame.width(), frame.height())
            && (self.x | self.y | self.w | self.h) & 1 == 0
            && self.w >= 2
            && self.h >= 2
            && self.x.saturating_add(self.w) <= spec.width
            && self.y.saturating_add(self.h) <= spec.height
    }
}

/// Counters a layout canvas keeps (read by tests and diagnostics).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutCounters {
    /// Frames composed by this canvas.
    pub composed: u64,
    /// Full-frame identity placements forwarded without a canvas allocation or copy.
    pub forwarded: u64,
    /// Aligned resized cells supplied by an existing pre-encode fit.
    pub shared_fits: u64,
    /// Aligned resized cells drawn directly with the box filter.
    pub box_blits: u64,
    /// Compatible immutable render used from another canvas this tick.
    pub reused: u64,
    /// Ticks held because every buffer was still in use downstream.
    pub held_no_buffer: u64,
    /// Cells drawn as their slate because the tile had alpha or another tag.
    pub undrawable_cells: u64,
    /// Cells drawn as their slate because the source had no picture.
    pub slate_cells: u64,
}

/// One routed layout's compose state on the aux thread.
pub struct LayoutCanvas {
    layout: Arc<RoutedLayout>,
    cells: Vec<CellPlan>,
    spec: LayoutCanvasSpec,
    ring: Vec<Arc<Nv12Image>>,
    slates: HashMap<FailoverSlate, Arc<Nv12Image>>,
    /// Per-cell column map scratch, reused every tick.
    columns: Vec<u32>,
    /// Per-cell resolved pictures, reused every tick.
    pictures: Vec<Arc<Nv12Image>>,
    /// Per source-bound cell (draw order): the `TileRead` state compose saw
    /// this tick (`NoSignal` when the store is missing). Reused every tick.
    states: Vec<(Arc<str>, SourceState)>,
    /// Per source-bound cell (same order as `states`): the frame compose read
    /// this tick, when [`LayoutCanvas::keep_frames`] is on (the overlay
    /// bake's fault detection reads it; no second store read). Reused.
    frames: Vec<Option<Arc<Nv12Image>>>,
    keep_frames: bool,
    counters: LayoutCounters,
    warned: bool,
}

impl std::fmt::Debug for LayoutCanvas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayoutCanvas")
            .field("layout", &self.layout.id)
            .field("counters", &self.counters)
            .finish_non_exhaustive()
    }
}

/// The reference compositor's cell rectangle: the floor of each normalised
/// edge times the canvas extent (`multiview_engine::drive::cell_dst_rect`).
#[must_use]
pub fn cell_rect(cell: &multiview_core::layout::Cell, cw: u32, ch: u32) -> (u32, u32, u32, u32) {
    let edge = |frac: f32, extent: u32| -> u32 {
        if !frac.is_finite() || frac <= 0.0 {
            return 0;
        }
        let value = f64::from(frac) * f64::from(extent);
        if value >= f64::from(extent) {
            return extent;
        }
        // Largest integer <= value, by bisection (no `as` casts).
        let (mut lo, mut hi) = (0u32, extent);
        while lo < hi {
            let mid = lo.saturating_add((hi - lo).saturating_add(1) / 2);
            if f64::from(mid) <= value {
                lo = mid;
            } else {
                hi = mid.saturating_sub(1);
            }
        }
        lo
    };
    let left = edge(cell.x, cw);
    let top = edge(cell.y, ch);
    let right = edge(cell.x + cell.w, cw);
    let bottom = edge(cell.y + cell.h, ch);
    (
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    )
}

/// The reference compositor's nearest-neighbour axis map.
#[must_use]
pub fn map_axis(d: u32, src: u32, dst: u32) -> u32 {
    if dst == 0 || src == 0 {
        return 0;
    }
    if src == dst {
        return d.min(src - 1);
    }
    let idx = u64::from(d) * u64::from(src) / u64::from(dst);
    u32::try_from(idx.min(u64::from(src - 1))).unwrap_or(src - 1)
}

impl LayoutCanvas {
    /// Build the compose state for `layout` on `spec` (rare: once per take of
    /// a new layout body). `None` when the layout's canvas is not the output
    /// canvas (never composed at a wrong size).
    #[must_use]
    pub fn new(layout: Arc<RoutedLayout>, spec: LayoutCanvasSpec) -> Option<Self> {
        if layout.layout.canvas.width != spec.width || layout.layout.canvas.height != spec.height {
            return None;
        }
        let mut order: Vec<usize> = (0..layout.layout.cells.len()).collect();
        order.sort_by_key(|&i| layout.layout.cells.get(i).map_or(i32::MIN, |c| c.z));
        let cells = order
            .iter()
            .filter_map(|&i| {
                let cell = layout.layout.cells.get(i)?;
                let (x, y, w, h) = cell_rect(cell, spec.width, spec.height);
                Some(CellPlan {
                    index: i,
                    source: cell.source.as_deref().map(Arc::from),
                    slate: layout.slates.get(i).copied().unwrap_or_default(),
                    x,
                    y,
                    w,
                    h,
                })
            })
            .collect();
        Some(Self {
            layout,
            cells,
            spec,
            ring: Vec::new(),
            slates: HashMap::new(),
            columns: Vec::new(),
            pictures: Vec::new(),
            states: Vec::new(),
            frames: Vec::new(),
            keep_frames: false,
            counters: LayoutCounters::default(),
            warned: false,
        })
    }

    /// The layout this canvas composes.
    #[must_use]
    pub fn layout(&self) -> &Arc<RoutedLayout> {
        &self.layout
    }

    /// The counters so far.
    #[must_use]
    pub const fn counters(&self) -> LayoutCounters {
        self.counters
    }

    /// Per source-bound cell, the state the last [`LayoutCanvas::compose`]
    /// read from its store (`NoSignal` for a missing store) — what the
    /// layout's state chips show this tick.
    #[must_use]
    pub fn cell_states(&self) -> &[(Arc<str>, SourceState)] {
        &self.states
    }

    /// Keep each source-bound cell's read frame for the tick (one `Arc`
    /// clone per cell) so the overlay bake can probe content faults without
    /// reading the stores again. Off by default (a clean layout pays nothing).
    pub fn keep_frames(&mut self, on: bool) {
        self.keep_frames = on;
        if !on {
            self.frames.clear();
        }
    }

    /// Per source-bound cell (parallel to [`LayoutCanvas::cell_states`]): the
    /// frame the last compose read (`None`: no picture), when
    /// [`LayoutCanvas::keep_frames`] is on; empty otherwise.
    #[must_use]
    pub fn cell_frames(&self) -> &[Option<Arc<Nv12Image>>] {
        &self.frames
    }

    /// Release decoder references after the bake without disabling next tick's probes.
    #[cfg(feature = "overlay")]
    pub(crate) fn release_probe_frames(&mut self) {
        self.frames.clear();
    }

    fn slate(&mut self, policy: FailoverSlate) -> Option<Arc<Nv12Image>> {
        if let Some(image) = self.slates.get(&policy) {
            return Some(Arc::clone(image));
        }
        let image = multiview_engine::slate::failover_slate_image(
            policy,
            self.spec.width,
            self.spec.height,
            self.spec.color,
        )
        .ok()?;
        let image = Arc::new(image);
        self.slates.insert(policy, Arc::clone(&image));
        Some(image)
    }

    fn free_buffer(&mut self) -> Option<usize> {
        if let Some(index) = self.ring.iter_mut().position(|b| Arc::get_mut(b).is_some()) {
            return Some(index);
        }
        if self.ring.len() < LAYOUT_RING_BUFFERS {
            let [y, cb, cr] = self.spec.background;
            let image = Nv12Image::solid(
                self.spec.width,
                self.spec.height,
                y,
                cb,
                cr,
                self.spec.tag(),
            )
            .ok()?;
            self.ring.push(Arc::new(image));
            return Some(self.ring.len() - 1);
        }
        None
    }

    /// Restore tick metadata after a compatible immutable shared render.
    pub fn use_shared_render(
        &mut self,
        states: &[(Arc<str>, SourceState)],
        frames: &[Option<Arc<Nv12Image>>],
    ) {
        self.states.clear();
        self.states.extend_from_slice(states);
        self.frames.clear();
        if self.keep_frames {
            self.frames.extend_from_slice(frames);
        }
    }

    /// Count one compatible render supplied by another layout canvas.
    pub fn note_shared_render(&mut self) {
        self.counters.reused += 1;
    }

    /// Compose the layout at `pts` from `stores`. `None` holds the bus (every
    /// buffer is still in use downstream). Never blocks: one `read_at` per
    /// bound cell and integer copies into a reused buffer.
    pub fn compose(&mut self, stores: &StoreLookup, pts: MediaTime) -> Option<Arc<Nv12Image>> {
        self.compose_with_fits(
            |id| {
                stores(id).map_or(multiview_framestore::TileRead::NoSignal, |store| {
                    store.read_at(pts)
                })
            },
            |_, _, _| None,
        )
    }

    /// Exact box-filter surfaces are optional. The cache miss and hit paths
    /// must be byte-identical, including when an output is removed mid-show.
    pub(crate) fn compose_with_fits(
        &mut self,
        observe: impl FnMut(&Arc<str>) -> multiview_framestore::TileRead<Nv12Image>,
        fitted: impl FnMut(&Nv12Image, u32, u32) -> Option<Arc<Nv12Image>>,
    ) -> Option<Arc<Nv12Image>> {
        self.compose_with_history(observe, fitted, &[])
    }

    /// Prior clean pictures are indexed in solved order. They are neither
    /// source observations nor new audio/tally contributors.
    pub(crate) fn compose_with_history(
        &mut self,
        mut observe: impl FnMut(&Arc<str>) -> multiview_framestore::TileRead<Nv12Image>,
        mut fitted: impl FnMut(&Nv12Image, u32, u32) -> Option<Arc<Nv12Image>>,
        history: &[Option<Arc<Nv12Image>>],
    ) -> Option<Arc<Nv12Image>> {
        let use_box = self.layout.sampling == multiview_config::layout_doc::RoutedSampling::Box;
        // Resolve every cell's picture first (store reads are wait-free).
        let tag = self.spec.tag();
        let mut pictures = std::mem::take(&mut self.pictures);
        pictures.clear();
        self.states.clear();
        self.frames.clear();
        for i in 0..self.cells.len() {
            let Some(cell) = self.cells.get(i) else {
                break;
            };
            let policy = cell.slate;
            let read = cell.source.as_ref().map(&mut observe);
            if let Some(source) = cell.source.as_ref() {
                let state = read
                    .as_ref()
                    .map_or(SourceState::NoSignal, multiview_framestore::TileRead::state);
                self.states.push((Arc::clone(source), state));
            }
            let tile = match read {
                Some(read) => read.frame().cloned(),
                None => history.get(cell.index).cloned().flatten(),
            };
            if self.keep_frames && cell.source.is_some() {
                self.frames.push(tile.clone());
            }
            let picture = match tile {
                Some(tile) if tile.alpha_plane().is_none() && tile.color() == tag => Some(tile),
                Some(_) => {
                    self.counters.undrawable_cells += 1;
                    if !self.warned {
                        self.warned = true;
                        tracing::warn!(
                            layout = %self.layout.id,
                            "routing-aux: a routed layout cell carries alpha or another colour \
                             tag; it shows its slate (the integer path draws opaque, same-tag \
                             tiles only)"
                        );
                    }
                    self.slate(policy)
                }
                None => {
                    self.counters.slate_cells += 1;
                    self.slate(policy)
                }
            };
            let Some(picture) = picture else {
                pictures.clear();
                self.frames.clear();
                self.pictures = pictures;
                return None;
            };
            let cell = self.cells.get(i)?;
            if use_box && cell.box_resize(&picture, self.spec) {
                if let Some(shared) = fitted(&picture, cell.w, cell.h) {
                    self.counters.shared_fits += 1;
                    pictures.push(shared);
                    continue;
                }
            }
            pictures.push(picture);
        }
        // Keep the selected picture and all probe metadata from the same read.
        // The validated opaque full-screen case needs neither a background fill
        // nor an intermediate canvas. An overlay bake still owns its output.
        if let ([cell], [frame]) = (self.cells.as_slice(), pictures.as_slice()) {
            let size = (self.spec.width, self.spec.height);
            if (cell.x, cell.y) == (0, 0)
                && (cell.w, cell.h) == size
                && (frame.width(), frame.height()) == size
            {
                let result = pictures.pop();
                self.pictures = pictures;
                self.counters.forwarded += 1;
                return result;
            }
        }
        let Some(index) = self.free_buffer() else {
            self.counters.held_no_buffer += 1;
            pictures.clear();
            self.frames.clear();
            self.pictures = pictures;
            return None;
        };
        self.paint(index, &pictures, use_box);
        // Release the tiles now (last-good retention stays within the tick).
        pictures.clear();
        self.pictures = pictures;
        self.counters.composed += 1;
        self.ring.get(index).map(Arc::clone)
    }
    fn paint(&mut self, index: usize, pictures: &[Arc<Nv12Image>], use_box: bool) {
        let (canvas, background) = ((self.spec.width, self.spec.height), self.spec.background);
        let mut columns = std::mem::take(&mut self.columns);
        if let Some(image) = self.ring.get_mut(index).and_then(Arc::get_mut) {
            let (y_plane, uv_plane) = image.planes_mut();
            y_plane.fill(background[0]);
            let chroma = [background[1], background[2]];
            for pair in uv_plane.chunks_exact_mut(2) {
                pair.copy_from_slice(&chroma);
            }
            for (cell, picture) in self.cells.iter().zip(pictures) {
                if use_box && cell.box_resize(picture, self.spec) {
                    use crate::output_fit::Rect;
                    crate::nv12_blit::blit_region(
                        picture,
                        Rect::full(picture.width(), picture.height()),
                        canvas.0,
                        y_plane,
                        uv_plane,
                        Rect::new(cell.x, cell.y, cell.w, cell.h),
                    );
                    self.counters.box_blits += 1;
                } else {
                    draw_cell(picture, cell, canvas, y_plane, uv_plane, &mut columns);
                }
            }
        }
        self.columns = columns;
    }
}

/// Draw `src` scaled (nearest neighbour) into `cell` of the canvas planes,
/// exactly as the reference compositor places a tile:
///
/// * a zero destination extent means the source's own extent
///   (`Tile::eff_dst_w`/`eff_dst_h`);
/// * the rectangle is clipped to the canvas;
/// * luma is per pixel; a 2x2 chroma block takes the chroma of its
///   bottom-right pixel, written by the last (highest) cell covering that
///   pixel. That is the reference's last writer: its per-pixel `write_pixel`
///   writes the block's chroma for all four pixels in raster order.
///
/// All index arithmetic is `usize` from `u32` (no wrap on any canvas size), and
/// every walk is bounded by the plane, so a huge or odd geometry ends the walk
/// instead of looping.
fn draw_cell(
    src: &Nv12Image,
    cell: &CellPlan,
    canvas: (u32, u32),
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    columns: &mut Vec<u32>,
) {
    let to = |v: u32| usize::try_from(v).unwrap_or(usize::MAX);
    let (sw, sh) = (src.width(), src.height());
    if sw == 0 || sh == 0 {
        return;
    }
    let dst_w = if cell.w == 0 { sw } else { cell.w };
    let dst_h = if cell.h == 0 { sh } else { cell.h };
    let (cw, ch) = (to(canvas.0), to(canvas.1));
    let (x0, y0) = (to(cell.x), to(cell.y));
    // Clipped extents (pixels of the rect inside the canvas).
    let vis_w = to(dst_w).min(cw.saturating_sub(x0));
    let vis_h = to(dst_h).min(ch.saturating_sub(y0));
    if vis_w == 0 || vis_h == 0 {
        return;
    }
    let (sy, suv) = (src.y_plane(), src.uv_plane());
    let sw_u = to(sw);
    // An aligned 1:1 placement is a pair of row copies, not a resample.
    // Odd offsets need the reference bottom-right chroma rule below.
    if (sw, sh) == (dst_w, dst_h) && (x0 | y0 | vis_w | vis_h) & 1 == 0 {
        for (src_plane, dst_plane, top, rows) in
            [(sy, y_plane, y0, vis_h), (suv, uv_plane, y0 / 2, vis_h / 2)]
        {
            let from = src_plane.chunks_exact(sw_u).take(rows);
            let into = dst_plane.chunks_exact_mut(cw).skip(top);
            for (row, out) in from.zip(into) {
                if let (Some(s), Some(d)) = (row.get(..vis_w), out.get_mut(x0..x0 + vis_w)) {
                    d.copy_from_slice(s);
                }
            }
        }
        return;
    }
    columns.clear();
    columns.extend((0..dst_w).take(vis_w).map(|dx| map_axis(dx, sw, dst_w)));
    // Luma: every visible pixel of the rect.
    for (dy, row_index) in (0..dst_h).take(vis_h).zip(y0..) {
        let src_row = to(map_axis(dy, sh, dst_h)) * sw_u;
        let dst_row = row_index * cw + x0;
        let (Some(dst), Some(row)) = (
            y_plane.get_mut(dst_row..dst_row + vis_w),
            sy.get(src_row..src_row + sw_u),
        ) else {
            continue;
        };
        for (d, &sx) in dst.iter_mut().zip(columns.iter()) {
            if let Some(&v) = row.get(to(sx)) {
                *d = v;
            }
        }
    }
    // Chroma: blocks whose bottom-right pixel `(2bx + 1, 2by + 1)` lies in
    // the visible rect. The first such block is `start / 2`; the last ends
    // at the visible far edge.
    let (end_x, end_y) = (x0 + vis_w, y0 + vis_h);
    for by in (y0 / 2)..ch.div_ceil(2) {
        let py = 2 * by + 1;
        if py >= end_y {
            break;
        }
        if py < y0 {
            continue;
        }
        let dy = u32::try_from(py - y0).unwrap_or(u32::MAX);
        let src_cy = to(map_axis(dy, sh, dst_h) / 2);
        let dst_row = by * cw;
        for bx in (x0 / 2)..cw.div_ceil(2) {
            let px = 2 * bx + 1;
            if px >= end_x {
                break;
            }
            if px < x0 {
                continue;
            }
            let sx = columns.get(px - x0).copied().unwrap_or(0);
            let s = src_cy * sw_u + to(sx / 2) * 2;
            let d = dst_row + bx * 2;
            if let (Some(dst), Some(pair)) = (uv_plane.get_mut(d..d + 2), suv.get(s..s + 2)) {
                dst.copy_from_slice(pair);
            }
        }
    }
}

/// Encode the canvas background through the reference back half once (a
/// 2x2 composite with no tiles), so uncovered pixels match Program's.
///
/// # Errors
/// The reference compositor's error for an unsupported canvas colour.
pub fn background_codes(
    color: CanvasColor,
    background: multiview_compositor::blend::LinearRgba,
) -> Result<[u8; 3], multiview_compositor::error::Error> {
    let image = multiview_compositor::pipeline::composite(2, 2, color, background, &[])?;
    let y = image.y_plane().first().copied().unwrap_or(16);
    let cb = image.uv_plane().first().copied().unwrap_or(128);
    let cr = image.uv_plane().get(1).copied().unwrap_or(128);
    Ok([y, cb, cr])
}

#[cfg(test)]
#[path = "aux_layout_tests.rs"]
mod tests;
