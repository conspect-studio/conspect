//! The fixed-order color pipeline (invariant #8) and a small CPU reference
//! compositor over NV12.
//!
//! This module wires the pure color-math modules into the **one canonical
//! order** (color-management.md §2), which must never be reordered:
//!
//! detect 4 axes -> range expand -> YUV->RGB matrix -> linearize (EOTF) ->
//! primaries convert (in linear) -> scale + premultiplied-alpha blend (in
//! linear) -> OETF -> RGB->YUV + range compress -> tag output.
//!
//! The compositor here is a **CPU reference** (golden-frame, bit-exact on CPU);
//! the GPU/wgpu path is out of scope for this module and feature-gated off by
//! default. The canvas is fixed SDR BT.709 limited (ADR-C001); the working
//! blend space is linear BT.709-primaries RGB.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use multiview_core::color::{
    ColorInfo, ColorPrimaries, ColorRange, MatrixCoefficients, TransferCharacteristic,
};

use crate::blend::{over, LinearRgba, PremulRgba};
use crate::error::{Error, Result};
use crate::key::{key_factor, SceneMember, SceneMerge, TileGroup, TileKey};
use crate::transfer_lut::LutSet;
use crate::{matrix, primaries, range, transfer};

pub mod history;

/// The fixed canvas color description (ADR-C001).
///
/// Default is SDR BT.709 limited: BT.709 primaries, BT.709/BT.1886 transfer,
/// BT.709-NCL matrix, limited range. The working blend buffer is linear in the
/// canvas **primaries**; the canvas transfer is applied (OETF) only on encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanvasColor {
    /// Canvas primaries (gamut) — the linear blend space.
    pub primaries: ColorPrimaries,
    /// Canvas transfer (applied on the encode-side OETF).
    pub transfer: TransferCharacteristic,
    /// Canvas YUV<->RGB matrix (applied on the encode-side RGB->YUV).
    pub matrix: MatrixCoefficients,
    /// Canvas quantization range (applied on the encode-side compression).
    pub range: ColorRange,
}

impl Default for CanvasColor {
    /// The default SDR BT.709 limited canvas (ADR-C001).
    fn default() -> Self {
        Self {
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristic::Bt709,
            matrix: MatrixCoefficients::Bt709,
            range: ColorRange::Limited,
        }
    }
}

impl CanvasColor {
    /// The [`ColorInfo`] this canvas tags its output with (the "tag output"
    /// step). Tagging only labels; the pixels were produced to match.
    #[must_use]
    pub const fn output_tag(self) -> ColorInfo {
        ColorInfo {
            primaries: self.primaries,
            transfer: self.transfer,
            matrix: self.matrix,
            range: self.range,
        }
    }
}

/// Convert one tile YUV sample (8-bit code values) through the **front half**
/// of the fixed pipeline into linear RGB in the **canvas gamut**, ready to
/// blend.
///
/// Order, exactly: range-expand -> YUV->RGB matrix (gamma R'G'B') ->
/// linearize (tile EOTF) -> primaries convert into the canvas gamut (linear).
///
/// `tile_color` must be fully resolved (no `Unspecified` axis); run
/// [`ColorInfo::resolve_defaults`] first.
///
/// # Errors
///
/// Returns [`Error::UnresolvedColor`] if any axis is unspecified, or the
/// `Unsupported*` variants when an axis has no CPU-reference implementation.
pub fn tile_yuv_to_canvas_linear(
    y8: u8,
    cb8: u8,
    cr8: u8,
    tile_color: ColorInfo,
    canvas: CanvasColor,
) -> Result<[f32; 3]> {
    let lin = tile_yuv_to_tile_linear(y8, cb8, cr8, tile_color)?;
    // 4. primaries convert into the canvas gamut (linear light).
    let conv = primaries::convert_matrix(tile_color.primaries, canvas.primaries)?;
    Ok(primaries::apply(conv, lin))
}

/// Steps 1-3 of the front half: range-expand -> YUV->RGB matrix -> tile EOTF,
/// giving linear RGB in the **tile's own gamut** (before the primaries
/// convert). [`tile_yuv_to_canvas_linear`] is exactly this followed by step 4.
/// A chroma key measures its distance here (ADR-C007 §3).
///
/// # Errors
///
/// As [`tile_yuv_to_canvas_linear`].
pub fn tile_yuv_to_tile_linear(
    y8: u8,
    cb8: u8,
    cr8: u8,
    tile_color: ColorInfo,
) -> Result<[f32; 3]> {
    // detect/resolve guard: the kernel never sees Unspecified.
    let tile_range = range::require_resolved(tile_color.range)?;
    if tile_color.transfer == TransferCharacteristic::Unspecified {
        return Err(Error::UnresolvedColor("transfer"));
    }
    if tile_color.matrix == MatrixCoefficients::Unspecified {
        return Err(Error::UnresolvedColor("matrix"));
    }
    if tile_color.primaries == ColorPrimaries::Unspecified {
        return Err(Error::UnresolvedColor("primaries"));
    }

    // 1. range expand (code-value space).
    let y = range::expand_luma(y8, tile_range);
    let cb = range::expand_chroma(cb8, tile_range);
    let cr = range::expand_chroma(cr8, tile_range);

    // 2. YUV' -> R'G'B' (gamma-encoded).
    let rgb_gamma = matrix::yuv_to_rgb(y, cb, cr, tile_color.matrix)?;

    // 3. linearize via the tile's own EOTF.
    Ok([
        transfer::eotf(rgb_gamma[0], tile_color.transfer)?,
        transfer::eotf(rgb_gamma[1], tile_color.transfer)?,
        transfer::eotf(rgb_gamma[2], tile_color.transfer)?,
    ])
}

/// Convert a linear RGB triple in the **canvas gamut** through the **back half**
/// of the fixed pipeline into output YUV 8-bit code values.
///
/// Order, exactly: canvas OETF -> RGB->YUV (canvas matrix) -> range compress.
///
/// # Errors
///
/// Returns an `Unsupported*` variant if a canvas axis has no CPU-reference
/// implementation.
pub fn canvas_linear_to_output_yuv(lin: [f32; 3], canvas: CanvasColor) -> Result<[u8; 3]> {
    // 6. canvas OETF (linear -> gamma code values).
    let gamma = [
        transfer::oetf(lin[0], canvas.transfer)?,
        transfer::oetf(lin[1], canvas.transfer)?,
        transfer::oetf(lin[2], canvas.transfer)?,
    ];
    // 7. RGB -> YUV with the canvas matrix.
    let yuv = matrix::rgb_to_yuv(gamma[0], gamma[1], gamma[2], canvas.matrix)?;
    // 8. range compress to 8-bit code values.
    Ok([
        range::compress_luma(yuv[0], canvas.range),
        range::compress_chroma(yuv[1], canvas.range),
        range::compress_chroma(yuv[2], canvas.range),
    ])
}

/// Convert one 8-bit sRGB-ish RGB sample to the canvas's output YUV code values.
///
/// Runs the canonical back half of the fixed colour pipeline (inv #8): per-channel
/// EOTF to linear light, then [`canvas_linear_to_output_yuv`]. Used by the
/// synthetic `solid`/`bars` source constructors so their colours land in exactly
/// the canvas output space a decoded source's samples are converted into.
fn rgb_to_canvas_yuv(r: u8, g: u8, b: u8, canvas: CanvasColor) -> Result<[u8; 3]> {
    let lin = [
        transfer::eotf(f32::from(r) / 255.0, canvas.transfer)?,
        transfer::eotf(f32::from(g) / 255.0, canvas.transfer)?,
        transfer::eotf(f32::from(b) / 255.0, canvas.transfer)?,
    ];
    canvas_linear_to_output_yuv(lin, canvas)
}

// Zero is reserved for an uncacheable image. On exhaustion, disable new
// identities permanently rather than wrap and alias any still-resident plane.
fn next_publication_id() -> Option<std::num::NonZeroU64> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut id = NEXT.load(Ordering::Relaxed);
    loop {
        let valid = std::num::NonZeroU64::new(id)?;
        match NEXT.compare_exchange_weak(
            id,
            id.wrapping_add(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Some(valid),
            Err(current) => id = current,
        }
    }
}

/// A tiny owned NV12 image: a `width x height` Y plane followed by a
/// `width x (height/2)` interleaved Cb/Cr plane (4:2:0 semi-planar).
///
/// This is the CPU-reference pixel container — the GPU path uses native
/// surfaces and never materializes one of these. Width and height are required
/// to be even (4:2:0 chroma subsampling).
#[derive(Debug)]
pub struct Nv12Image {
    publication_id: Option<std::num::NonZeroU64>,
    width: u32,
    height: u32,
    y_plane: Vec<u8>,
    uv_plane: Vec<u8>,
    /// Full-resolution straight-alpha bytes only for alpha media.
    alpha_plane: Option<Vec<u8>>,
    alpha_return: Option<Arc<AlphaPlanePool>>,
    /// The resolved color of these samples.
    color: ColorInfo,
    /// Optional return path for CPU-compositor output planes. Images built by
    /// public constructors leave this `None`; only the persistent CPU backend
    /// leases planes from its pool and installs a return path.
    plane_return: Option<Arc<PlaneReturn>>,
    // Dropped after the planes, including when a reader outlives its writer.
    history_charge: Option<Arc<history::Charge>>,
}

impl Clone for Nv12Image {
    fn clone(&self) -> Self {
        // A clone owns independent bytes and therefore must not return them into
        // the source image's lease. This preserves the old deep-clone semantics.
        Self {
            // A byte-identical clone can reuse uploads. An exclusive write to
            // either image changes only that image's ID before access escapes.
            publication_id: self.publication_id,
            width: self.width,
            height: self.height,
            y_plane: self.y_plane.clone(),
            uv_plane: self.uv_plane.clone(),
            alpha_plane: self.alpha_plane.clone(),
            alpha_return: None,
            color: self.color,
            plane_return: None,
            history_charge: None,
        }
    }
}

impl PartialEq for Nv12Image {
    fn eq(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.y_plane == other.y_plane
            && self.uv_plane == other.uv_plane
            && self.alpha_plane == other.alpha_plane
            && self.color == other.color
    }
}

impl Eq for Nv12Image {}

impl Drop for Nv12Image {
    fn drop(&mut self) {
        if let (Some(alpha), Some(pool)) = (self.alpha_plane.take(), self.alpha_return.take()) {
            pool.give_back(alpha);
        }
        let Some(return_to) = self.plane_return.take() else {
            return;
        };
        let y = core::mem::take(&mut self.y_plane);
        let uv = core::mem::take(&mut self.uv_plane);
        return_to.give_back(y, uv);
    }
}

/// Bounded reusable alpha storage for media/graphics fills. Opaque frames do
/// not acquire a buffer. This pool retains at most one returned plane. The
/// return path (frame drop) only ever `try_lock`s: under contention the plane
/// is freed rather than pooled, so dropping a frame never waits on a producer.
#[derive(Debug, Default)]
pub struct AlphaPlanePool {
    spare: std::sync::Mutex<Option<Vec<u8>>>,
    /// Returned planes freed instead of pooled because the lock was busy.
    contended: AtomicU64,
}

impl AlphaPlanePool {
    /// Attach a full-resolution straight-alpha plane to an NV12 image.
    ///
    /// # Errors
    /// Returns [`Error::Geometry`] when the alpha plane does not match the image.
    pub fn attach(self: &Arc<Self>, image: Nv12Image, alpha: &[u8]) -> Result<Nv12Image> {
        let expected = image.y_plane.len();
        if alpha.len() != expected {
            return Err(Error::Geometry(format!(
                "alpha plane length {} != expected {expected}",
                alpha.len()
            )));
        }
        self.attach_with(image, |plane| {
            plane.copy_from_slice(alpha);
            Ok(())
        })
    }

    /// Attach a full-resolution straight-alpha plane that `fill` writes in
    /// place into the pooled buffer (`width * height` bytes, row-major, no
    /// padding). This is the copy-once form for producers whose alpha lives in
    /// a strided or packed source (the media player's decoded alpha, #391):
    /// the pooled plane is the only destination, so no scratch plane is needed.
    ///
    /// The buffer handed to `fill` is the reused spare when one was returned,
    /// so its prior contents are unspecified; `fill` must write every byte.
    ///
    /// # Errors
    /// Whatever `fill` returns; the leased plane goes back to the pool and the
    /// image is dropped on error.
    pub fn attach_with<F>(self: &Arc<Self>, mut image: Nv12Image, fill: F) -> Result<Nv12Image>
    where
        F: FnOnce(&mut [u8]) -> Result<()>,
    {
        let expected = image.y_plane.len();
        // The lock guards only the `Option::take`; it is released before the
        // resize and `fill` (copy/scale/extract), so a concurrent return is
        // never turned away by work done here.
        let mut spare = self
            .spare
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut plane = spare.take().unwrap_or_default();
        drop(spare);
        plane.resize(expected, 0);
        if let Err(err) = fill(&mut plane) {
            self.give_back(plane);
            return Err(err);
        }
        image.invalidate_publication();
        image.alpha_plane = Some(plane);
        image.alpha_return = Some(Arc::clone(self));
        Ok(image)
    }

    /// Number of planes this pool currently retains for reuse (0 or 1). The
    /// pool never retains more, so a steady producer cannot grow memory
    /// through it.
    #[must_use]
    pub fn retained(&self) -> usize {
        let spare = self
            .spare
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        usize::from(spare.is_some())
    }

    /// Returned planes this pool freed instead of retaining because its lock
    /// was momentarily held when the last holder dropped the frame (the
    /// return path never waits; see [`Nv12Image`]'s `Drop`).
    #[must_use]
    pub fn contended_drops(&self) -> u64 {
        self.contended.load(Ordering::Relaxed)
    }

    /// Offer a returned plane back for reuse. Runs from [`Nv12Image`]'s
    /// `Drop`, which can be the output clock thread letting go of the last
    /// reference, so it never waits (invariants #1/#10, data-plane safety
    /// §4): when the lock is busy (a producer is leasing) the plane is freed
    /// instead of pooled. Retention stays bounded at one plane either way.
    fn give_back(&self, plane: Vec<u8>) {
        let mut spare = match self.spare.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                self.contended.fetch_add(1, Ordering::Relaxed);
                drop(plane);
                return;
            }
        };
        if spare.is_none() {
            *spare = Some(plane);
        } else {
            // Drop the surplus plane outside the lock.
            drop(spare);
            drop(plane);
        }
    }
}

/// Spare output planes kept per plane kind. A composited canvas is shared
/// (`Arc`) by the encode hand-off, the preview and the held last-good frame,
/// so its planes come back whenever the last of them lets go, sometimes
/// several in one tick and then none (#311 reopen). Three spares absorb that
/// jitter so a steady run never allocates a plane on the clock thread; any
/// further return is dropped, so retained memory stays bounded (3 canvases).
const PLANE_SPARES: usize = 3;

/// Shared return path for CPU-compositor output-plane leases. `Nv12Image::drop`
/// pushes its two vectors back into these bounded caches (at most
/// [`PLANE_SPARES`] each); beyond that a returned plane is dropped rather than
/// growing memory without bound. Each lock guards only a `Vec` push or pop of
/// the spare list (never a copy, an allocation of plane size, or a wait on a
/// consumer).
///
/// Neither side ever waits on these locks (invariants #1/#10, data-plane
/// safety §4). The return runs from [`Nv12Image`]'s `Drop`, on whichever
/// thread lets go of the last reference (the output clock, an encoder, a
/// preview); the lease runs on the clock. Both only `try_lock`: a contended
/// return frees the plane instead of caching it, a contended lease allocates
/// a fresh plane instead of reusing one. Each is counted; neither grows the
/// cache past [`PLANE_SPARES`], so a descheduled holder of one of these locks
/// costs at most an allocation, never a stalled tick.
#[derive(Debug, Default)]
struct PlaneReturn {
    y: std::sync::Mutex<Vec<Vec<u8>>>,
    uv: std::sync::Mutex<Vec<Vec<u8>>>,
    /// Returned planes freed instead of cached because the lock was busy.
    contended_returns: AtomicU64,
    /// Leases served by a fresh allocation because the lock was busy.
    contended_leases: AtomicU64,
}

impl PlaneReturn {
    /// Return a completed frame's planes into the bounded caches. Never
    /// waits: a busy cache frees the plane (see the type docs). Poison is
    /// recovered (hot-path safety).
    fn give_back(&self, y: Vec<u8>, uv: Vec<u8>) {
        self.keep(&self.y, y);
        self.keep(&self.uv, uv);
    }

    fn keep(&self, slot: &std::sync::Mutex<Vec<Vec<u8>>>, plane: Vec<u8>) {
        let mut spares = match slot.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                self.contended_returns.fetch_add(1, Ordering::Relaxed);
                drop(plane);
                return;
            }
        };
        if spares.len() < PLANE_SPARES {
            // Capacity is reserved once (`take_plane`), so this push
            // normally never reallocates the list (at most once, if every
            // lease so far found the lock busy).
            spares.push(plane);
        } else {
            // Drop the surplus plane outside the lock.
            drop(spares);
            drop(plane);
        }
    }
}

impl Nv12Image {
    // Safe borrows prevent publication while either mutable plane is live.
    fn invalidate_publication(&mut self) {
        self.publication_id = next_publication_id();
    }

    /// Process-local immutable sample identity, shared by byte-identical clones.
    /// Mutable access invalidates it before exposing bytes. Not a timestamp:
    /// consumers still stamp each presentation from their own clock tick.
    /// `None` disables caching permanently after identity exhaustion.
    #[must_use]
    pub const fn publication_id(&self) -> Option<std::num::NonZeroU64> {
        self.publication_id
    }

    /// Build an NV12 image from explicit planes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Geometry`] if `width`/`height` are not both even and
    /// positive, or if a plane length does not match the geometry
    /// (`y = width*height`, `uv = width*height/2`).
    pub fn new(
        width: u32,
        height: u32,
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
        color: ColorInfo,
    ) -> Result<Self> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(Error::Geometry(format!(
                "NV12 dimensions must be positive and even (got {width}x{height})"
            )));
        }
        let pixels = usize::try_from(width)
            .ok()
            .zip(usize::try_from(height).ok())
            .ok_or_else(|| Error::Geometry("dimensions overflow usize".to_owned()))?;
        let y_len = pixels.0 * pixels.1;
        let uv_len = y_len / 2;
        if y_plane.len() != y_len {
            return Err(Error::Geometry(format!(
                "Y plane length {} != expected {y_len}",
                y_plane.len()
            )));
        }
        if uv_plane.len() != uv_len {
            return Err(Error::Geometry(format!(
                "UV plane length {} != expected {uv_len}",
                uv_plane.len()
            )));
        }
        Ok(Self {
            publication_id: next_publication_id(),
            width,
            height,
            y_plane,
            uv_plane,
            alpha_plane: None,
            alpha_return: None,
            color,
            plane_return: None,
            history_charge: None,
        })
    }

    /// Build an NV12 image whose output planes return to `plane_return` on drop.
    /// Geometry validation is identical to [`Nv12Image::new`]; this private
    /// constructor is used by the CPU compositor and overlay plane leases.
    fn new_pooled(
        width: u32,
        height: u32,
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
        color: ColorInfo,
        plane_return: Arc<PlaneReturn>,
    ) -> Result<Self> {
        let mut image = Self::new(width, height, y_plane, uv_plane, color)?;
        image.plane_return = Some(plane_return);
        Ok(image)
    }

    /// A solid-color NV12 image filled with the given 8-bit `(y, cb, cr)` code
    /// values; useful for tests and placeholder cards.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Geometry`] if `width`/`height` are not both even and
    /// positive.
    pub fn solid(width: u32, height: u32, y: u8, cb: u8, cr: u8, color: ColorInfo) -> Result<Self> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(Error::Geometry(format!(
                "NV12 dimensions must be positive and even (got {width}x{height})"
            )));
        }
        let (w, h) = (
            usize::try_from(width).map_err(|_| Error::Geometry("width overflow".to_owned()))?,
            usize::try_from(height).map_err(|_| Error::Geometry("height overflow".to_owned()))?,
        );
        let y_plane = vec![y; w * h];
        let mut uv_plane = vec![0_u8; w * h / 2];
        for pair in uv_plane.chunks_exact_mut(2) {
            if let [u, v] = pair {
                *u = cb;
                *v = cr;
            }
        }
        Ok(Self {
            publication_id: next_publication_id(),
            width,
            height,
            y_plane,
            uv_plane,
            alpha_plane: None,
            alpha_return: None,
            color,
            plane_return: None,
            history_charge: None,
        })
    }

    /// A solid NV12 source filled with an 8-bit sRGB-ish `(r, g, b)` colour,
    /// converted into the canvas output space (inv #8) and tagged with the
    /// canvas's output [`ColorInfo`]. The synthetic `solid` source kind (ADR-0027).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Geometry`] for non-positive/odd dimensions, or an
    /// `Unsupported*` colour variant if a canvas axis has no CPU implementation.
    pub fn solid_rgb(
        width: u32,
        height: u32,
        r: u8,
        g: u8,
        b: u8,
        canvas: CanvasColor,
    ) -> Result<Self> {
        let [y, cb, cr] = rgb_to_canvas_yuv(r, g, b, canvas)?;
        Self::solid(width, height, y, cb, cr, canvas.output_tag())
    }

    /// 75 % colour bars (7 equal vertical bands, left→right: white, yellow, cyan,
    /// green, magenta, red, blue) in the canvas output space. The synthetic
    /// `bars` source kind (ADR-0027) — the standard line-up signal.
    ///
    /// The classic descending-luma staircase falls out of the colour conversion;
    /// it is the content-aware property the tests assert.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Geometry`] for non-positive/odd dimensions, or an
    /// `Unsupported*` colour variant if a canvas axis has no CPU implementation.
    pub fn color_bars(width: u32, height: u32, canvas: CanvasColor) -> Result<Self> {
        // 75 % amplitude bars (191 = 0.75 * 255).
        const BARS: [(u8, u8, u8); 7] = [
            (191, 191, 191), // white
            (191, 191, 0),   // yellow
            (0, 191, 191),   // cyan
            (0, 191, 0),     // green
            (191, 0, 191),   // magenta
            (191, 0, 0),     // red
            (0, 0, 191),     // blue
        ];
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(Error::Geometry(format!(
                "NV12 dimensions must be positive and even (got {width}x{height})"
            )));
        }
        let yuv = BARS
            .iter()
            .map(|&(r, g, b)| rgb_to_canvas_yuv(r, g, b, canvas))
            .collect::<Result<Vec<[u8; 3]>>>()?;
        let n = yuv.len();
        let (w, h) = (
            usize::try_from(width).map_err(|_| Error::Geometry("width overflow".to_owned()))?,
            usize::try_from(height).map_err(|_| Error::Geometry("height overflow".to_owned()))?,
        );
        // The bar covering output column `x` (left→right), as its YUV triple.
        let bar_of = |x: usize| -> [u8; 3] {
            let idx = (x.saturating_mul(n) / w).min(n.saturating_sub(1));
            yuv.get(idx).copied().unwrap_or([16, 128, 128])
        };
        let mut y_plane = Vec::with_capacity(w.saturating_mul(h));
        for _row in 0..h {
            for x in 0..w {
                let [luma, _, _] = bar_of(x);
                y_plane.push(luma);
            }
        }
        // NV12 chroma: one interleaved Cb,Cr per 2×2 block; sample the block's
        // left column (bars are wide, so the block never straddles two bars at
        // any sane width).
        let mut uv_plane = Vec::with_capacity(w.saturating_mul(h) / 2);
        for _crow in 0..(h / 2) {
            for cx in 0..(w / 2) {
                let [_, cb, cr] = bar_of(cx.saturating_mul(2));
                uv_plane.push(cb);
                uv_plane.push(cr);
            }
        }
        Self::new(width, height, y_plane, uv_plane, canvas.output_tag())
    }

    /// Image width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Image height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// The resolved color of these samples.
    #[must_use]
    pub const fn color(&self) -> ColorInfo {
        self.color
    }

    /// Borrow the Y plane.
    #[must_use]
    pub fn y_plane(&self) -> &[u8] {
        &self.y_plane
    }

    /// Borrow the optional full-resolution straight-alpha plane.
    #[must_use]
    pub fn alpha_plane(&self) -> Option<&[u8]> {
        self.alpha_plane.as_deref()
    }

    /// Borrow the interleaved Cb/Cr plane.
    #[must_use]
    pub fn uv_plane(&self) -> &[u8] {
        &self.uv_plane
    }

    /// Mutably borrow the Y and interleaved Cb/Cr planes together, for an
    /// owner that redraws a reusable buffer in place (the routing aux
    /// letterbox ring). Geometry and colour tag are unchanged.
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u8]) {
        self.invalidate_publication();
        (&mut self.y_plane, &mut self.uv_plane)
    }

    /// Sample the `(y, cb, cr)` 8-bit code values at integer pixel `(x, y)`
    /// (nearest, no chroma interpolation — the reference uses simple chroma
    /// replication; correct chroma siting is a GPU concern out of scope here).
    ///
    /// Returns [`None`] if `(x, py)` is outside the image.
    #[must_use]
    pub fn sample(&self, x: u32, py: u32) -> Option<(u8, u8, u8)> {
        if x >= self.width || py >= self.height {
            return None;
        }
        let w = usize::try_from(self.width).ok()?;
        let xi = usize::try_from(x).ok()?;
        let yi = usize::try_from(py).ok()?;
        let y = *self.y_plane.get(yi * w + xi)?;
        // Chroma is subsampled 2x2; the interleaved row stride is `w` bytes
        // (w/2 chroma pairs). Locate the chroma pair for this pixel.
        let cx = xi / 2;
        let cy = yi / 2;
        let uv_index = (cy * w) + (cx * 2);
        let cb = *self.uv_plane.get(uv_index)?;
        let cr = *self.uv_plane.get(uv_index + 1)?;
        Some((y, cb, cr))
    }
}

/// Read straight alpha at the source pixel, or treat an opaque image as one.
fn tile_alpha(image: &Nv12Image, x: u32, y: u32) -> f32 {
    let Some(alpha) = image.alpha_plane() else {
        return 1.0;
    };
    let index = usize::try_from(y)
        .ok()
        .zip(usize::try_from(image.width).ok())
        .and_then(|(row, width)| row.checked_mul(width))
        .and_then(|base| base.checked_add(usize::try_from(x).ok()?));
    index
        .and_then(|i| alpha.get(i))
        .map_or(1.0, |&a| f32::from(a) / 255.0)
}

/// One tile in the reference composite: a source image, the **destination
/// rectangle** it occupies on the canvas, and a uniform opacity.
///
/// The destination rectangle is `[dst_x, dst_x + dst_w) × [dst_y, dst_y + dst_h)`
/// in canvas pixels. When `dst_w`/`dst_h` differ from the source image's own
/// dimensions the compositor **scales-at-composite** (invariant #6: composite at
/// tile/cell resolution), resampling the NV12 source into the destination rect —
/// the cross-geometry router case (RT-6 / ADR-0034): a source decoded at a
/// canonical size composites correctly into a differently-sized cell, never
/// clipped or smeared. When they match, the placement is 1:1 (the prior
/// behaviour, byte-for-byte). The resample stays in NV12 (invariant #5: no
/// per-tile RGBA is materialised) and runs the identical fixed colour pipeline
/// (invariant #8) on each destination pixel's resampled source sample.
///
/// Build with [`Tile::placed`] (1:1) or [`Tile::scaled`] (explicit destination
/// size); the public fields remain accessible for direct construction.
#[derive(Debug, Clone)]
pub struct Tile<'a> {
    /// The source NV12 image (its own resolved color).
    pub image: &'a Nv12Image,
    /// Destination x (pixels) of the tile's top-left on the canvas.
    pub dst_x: u32,
    /// Destination y (pixels) of the tile's top-left on the canvas.
    pub dst_y: u32,
    /// Destination width (pixels) of the tile on the canvas. The source is
    /// scaled to this width when it differs from `image.width()`.
    pub dst_w: u32,
    /// Destination height (pixels) of the tile on the canvas. The source is
    /// scaled to this height when it differs from `image.height()`.
    pub dst_h: u32,
    /// Uniform tile opacity in `[0, 1]` (straight alpha). For a keyer this
    /// carries the keyer's on-air weight (ADR-0113 §3).
    pub opacity: f32,
    /// Optional key block (ADR-0113 §3): luma/linear matte, key source and
    /// mask. `None` is an ordinary tile, byte-for-byte the prior behaviour.
    pub key: Option<TileKey<'a>>,
    /// Scene group for an exact key-changing transition (ADR-0113 §2).
    /// [`TileGroup::Top`] (the default) is an ordinary layer.
    pub group: TileGroup,
    /// An optional wipe mask (ADR-0112 §3): its per-canvas-pixel coverage
    /// multiplies into the tile alpha at the one premultiply step.
    pub mask: Option<crate::mask::WipeMask>,
}

impl<'a> Tile<'a> {
    /// A tile placed **1:1** at `(dst_x, dst_y)` — the destination rectangle is
    /// exactly the source image's own size, so no resampling occurs. This is the
    /// prior placement behaviour, byte-for-byte.
    #[must_use]
    pub const fn placed(image: &'a Nv12Image, dst_x: u32, dst_y: u32, opacity: f32) -> Self {
        Self {
            image,
            dst_x,
            dst_y,
            dst_w: image.width,
            dst_h: image.height,
            opacity,
            key: None,
            group: TileGroup::Top,
            mask: None,
        }
    }

    /// A tile **scaled** into the destination rectangle
    /// `[dst_x, dst_x + dst_w) × [dst_y, dst_y + dst_h)`. When `dst_w`/`dst_h`
    /// differ from the source dimensions the compositor resamples the NV12 source
    /// into the rect at composite time (scale-at-composite; RT-6 / ADR-0034).
    #[must_use]
    pub const fn scaled(
        image: &'a Nv12Image,
        dst_x: u32,
        dst_y: u32,
        dst_w: u32,
        dst_h: u32,
        opacity: f32,
    ) -> Self {
        Self {
            image,
            dst_x,
            dst_y,
            dst_w,
            dst_h,
            opacity,
            key: None,
            group: TileGroup::Top,
            mask: None,
        }
    }

    /// Attach a key block (ADR-0113 §3): this tile becomes a keyer whose
    /// coverage is `opacity × mask × fill_alpha × matte`.
    #[must_use]
    pub const fn with_key(mut self, key: TileKey<'a>) -> Self {
        self.key = Some(key);
        self
    }

    /// Put this tile in a transition scene group (ADR-0113 §2).
    #[must_use]
    pub const fn in_group(mut self, group: TileGroup) -> Self {
        self.group = group;
        self
    }

    /// This tile, drawn through a wipe `mask` (ADR-0112 §3).
    #[must_use]
    pub const fn with_mask(mut self, mask: crate::mask::WipeMask) -> Self {
        self.mask = Some(mask);
        self
    }

    /// The mask coverage at canvas pixel `(px, py)` of a `canvas_w x canvas_h`
    /// canvas; `1` without a mask. `WipeMask` has public fields: a mask not
    /// valid for this canvas ([`crate::mask::WipeMask::is_valid_for`]) covers
    /// nothing, and any coverage is clamped to `[0, 1]` with NaN read as 0, so
    /// it can never poison the layers beneath.
    fn mask_coverage(&self, px: u32, py: u32, canvas_wh: (u32, u32)) -> f32 {
        self.mask.as_ref().map_or(1.0, |mask| {
            if mask.is_valid_for(canvas_wh.0, canvas_wh.1) {
                crate::key::unit(mask.coverage(px, py))
            } else {
                0.0
            }
        })
    }

    /// The destination width in pixels (the source is scaled to it). Falls back
    /// to the source image width if `dst_w` was left zero (defensive; the
    /// constructors always set it positive).
    #[must_use]
    const fn eff_dst_w(&self) -> u32 {
        if self.dst_w == 0 {
            self.image.width
        } else {
            self.dst_w
        }
    }

    /// The destination height in pixels (the source is scaled to it). Falls back
    /// to the source image height if `dst_h` was left zero (defensive).
    #[must_use]
    const fn eff_dst_h(&self) -> u32 {
        if self.dst_h == 0 {
            self.image.height
        } else {
            self.dst_h
        }
    }

    /// Map a destination-rect pixel offset `(ddx, ddy)` (relative to the tile's
    /// `dst_x`/`dst_y` top-left, both `< dst_w`/`dst_h`) to the source pixel it
    /// samples, using **nearest-neighbour** scaling. When the destination size
    /// equals the source size this is the identity (`ddx, ddy`), so a 1:1 tile is
    /// byte-for-byte the prior behaviour.
    ///
    /// Nearest-neighbour keeps the reference compositor deterministic and panic-
    /// free with no fractional-coordinate chroma siting to special-case; the GPU
    /// fast path can use bilinear/box filtering within its SSIM/PSNR budget.
    fn src_pixel_for(&self, ddx: u32, ddy: u32) -> (u32, u32) {
        let dst_w = self.eff_dst_w();
        let dst_h = self.eff_dst_h();
        let src_w = self.image.width;
        let src_h = self.image.height;
        // `(ddx * src_w) / dst_w`, computed in u64 to avoid overflow, clamped to
        // the last source column/row. No `as` casts (guardrail).
        let sx = map_axis(ddx, src_w, dst_w);
        let sy = map_axis(ddy, src_h, dst_h);
        (sx, sy)
    }
}

/// Nearest-neighbour map of a destination offset `d` in `[0, dst)` to a source
/// index in `[0, src)`: `floor(d * src / dst)`, clamped to `src - 1`. Total and
/// panic-free (u64 intermediate, no `as` cast). Returns `0` for a degenerate
/// `dst == 0` or `src == 0`.
fn map_axis(d: u32, src: u32, dst: u32) -> u32 {
    if dst == 0 || src == 0 {
        return 0;
    }
    if src == dst {
        return d.min(src.saturating_sub(1));
    }
    let num = u64::from(d).saturating_mul(u64::from(src));
    let idx = num / u64::from(dst);
    let clamped = idx.min(u64::from(src.saturating_sub(1)));
    u32::try_from(clamped).unwrap_or(src.saturating_sub(1))
}

// ============================================================================
// Reusable per-run composite scratch (efficiency findings #5 + #6)
//
// The CPU compositor runs one composite per output tick, forever (invariant #1).
// Two costs were paid every tick and are now paid once and reused, owned by the
// persistent backend ([`crate::backend::CpuScratch`]):
//   * #5 — the transfer LUTs ([`LutCache`]): thousands of pow/exp evaluations,
//     rebuilt only when the set of transfer characteristics in play changes.
//   * #6 — the per-band accumulator + coverage ([`ScratchPool`]/[`BandScratch`]):
//     the frame's largest transient, pooled instead of `vec!`-allocated per tick.
// The kernel is byte-for-byte unchanged — only where the memory comes from and
// how coverage is tracked (a generation stamp, not a cleared bool vec) changed;
// the oracle-equivalence proptest (`tests/composite_tile_driven.rs`) pins it.
// ============================================================================

/// A generation-stamped coverage map for the tile-driven kernel: `stamp[i]`
/// equal to the current generation means pixel `i` was touched by a tile this
/// composite. Advancing the generation each composite empties the whole map in
/// O(1) — no per-tick clear (the classic version-stamp trick) — which is what
/// lets the buffer be reused every tick instead of a fresh `vec![false; n]`
/// (finding #6). Grows monotonically; never shrinks.
#[derive(Debug, Default)]
pub(crate) struct Coverage {
    /// Per-pixel generation stamp. `0` is the permanent "never touched" sentinel
    /// (the generation starts at 1), so a freshly grown slot reads as uncovered
    /// with no explicit clear.
    stamp: Vec<u64>,
    /// The current composite's generation (advanced by [`Coverage::begin`]).
    gen: u64,
}

impl Coverage {
    /// Begin a new composite pass over `len` pixels, advancing the generation so
    /// every prior stamp reads as uncovered. Grows the stamp buffer when it is
    /// shorter than `len`; returns `true` iff a (re)allocation happened (for the
    /// pool's allocation counter). Never clears existing stamps.
    fn begin(&mut self, len: usize) -> bool {
        self.gen = self.gen.wrapping_add(1);
        if self.gen == 0 {
            // Generation wrapped (only after 2^64 composites): reset to 1 and
            // clear so the `0`-means-never sentinel stays sound. O(n), and
            // astronomically rare (≈ 9.7e9 years at 60 fps).
            self.gen = 1;
            self.stamp.fill(0);
        }
        if self.stamp.len() < len {
            self.stamp.resize(len, 0);
            true
        } else {
            false
        }
    }

    /// Whether pixel `i` was marked this composite. Out-of-range reads as
    /// uncovered (bounds-checked; never panics).
    fn is_covered(&self, i: usize) -> bool {
        self.stamp.get(i).copied() == Some(self.gen)
    }

    /// Mark pixel `i` covered this composite (a no-op if out of range).
    fn mark(&mut self, i: usize) {
        if let Some(slot) = self.stamp.get_mut(i) {
            *slot = self.gen;
        }
    }
}

/// One band's reusable composite scratch: the premultiplied-linear accumulator
/// and its coverage map, sized to the band's covered-row span and reused across
/// ticks (finding #6). Owned by the [`ScratchPool`]; one per worker band, index-
/// stable across ticks.
#[derive(Debug, Default)]
pub(crate) struct BandScratch {
    /// Premultiplied-linear accumulator over the band's covered span. Only the
    /// entries the coverage map marks are read back ([`encode_covered_pixels`]),
    /// so stale contents outside this tick's covered pixels are never observed —
    /// no per-tick reinitialisation of the accumulator is required either.
    acc: Vec<PremulRgba>,
    /// Coverage sentinel parallel to `acc`.
    cover: Coverage,
    /// Outgoing-scene accumulator of a key-changing transition (ADR-0113 §2).
    /// Empty until the first grouped composite; grow-only, pooled.
    scene_out: Vec<PremulRgba>,
    /// Incoming-scene accumulator, parallel to `scene_out`.
    scene_in: Vec<PremulRgba>,
}

/// The per-run pool of band scratch buffers the CPU compositor reuses every tick
/// instead of allocating per composite (finding #6; the CPU twin of the GPU
/// [`crate::gpu::pool::SurfacePool`]). Allocated lazily at warmup and grown
/// monotonically; steady-state ticks perform no allocation.
#[derive(Debug, Default)]
pub(crate) struct ScratchPool {
    team: Option<rayon_core::ThreadPool>,
    #[cfg(test)]
    worker_starts: std::sync::Arc<AtomicU64>,
    /// One [`BandScratch`] per parallel worker band (index-stable across ticks).
    bands: Vec<BandScratch>,
    /// Shared return path for completed output-plane leases. Kept in an `Arc`
    /// because a returned [`Nv12Image`] may outlive the synchronous composite
    /// call; its `Drop` returns the vectors without borrowing the backend.
    planes: Arc<PlaneReturn>,
    /// Count of buffer (re)allocations since construction — the authoritative
    /// counter the reuse test asserts is bounded (warmup only, not per tick).
    /// Atomic because the parallel bands bump it from their worker threads,
    /// exactly as `SurfacePool::alloc_count` does.
    alloc_count: AtomicU64,
}

impl ScratchPool {
    /// Start an opaque overlay output with independent, fully overwritten
    /// planes. Reuse storage, never publication identity or history charges.
    #[cfg(feature = "overlay")]
    pub(crate) fn copy_for_bake(&self, image: &Nv12Image) -> Result<Nv12Image> {
        let copy = |slot, source: &[u8]| {
            let mut plane = Self::take_spare(&self.planes, slot, source.len(), &self.alloc_count);
            plane.clear();
            plane.extend_from_slice(source);
            plane
        };
        Nv12Image::new_pooled(
            image.width(),
            image.height(),
            copy(&self.planes.y, image.y_plane()),
            copy(&self.planes.uv, image.uv_plane()),
            image.color(),
            Arc::clone(&self.planes),
        )
    }

    /// The number of scratch (re)allocations made since construction. Steady-
    /// state ticks must not increase this.
    #[must_use]
    pub(crate) fn alloc_count(&self) -> u64 {
        self.alloc_count.load(Ordering::Relaxed)
    }

    /// The number of per-band scratch slots the pool holds (grow-only high-water,
    /// [`ScratchPool::ensure_bands`]). The serial branch uses one band; the
    /// parallel branch grows this to the (clamped) worker count, so `>= 2` proves
    /// a composite actually fanned across the multi-band parallel path rather than
    /// the serial fallback. An observability/test seam, not part of the composite.
    #[must_use]
    pub(crate) fn band_count(&self) -> usize {
        self.bands.len()
    }

    /// Ensure at least `n_bands` band-scratch slots exist (grow-only), bumping the
    /// allocation counter for each new slot.
    fn ensure_bands(&mut self, n_bands: usize) {
        while self.bands.len() < n_bands {
            self.bands.push(BandScratch::default());
            self.alloc_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Lease output planes of exactly `y_len`/`uv_len` bytes. A returned vector
    /// with enough capacity is resized+zeroed in place; otherwise one new vector
    /// is allocated and counted. The image's `Drop` returns the vectors through
    /// the shared bounded spare cache ([`PLANE_SPARES`] per plane kind).
    fn lease_planes(&self, y_len: usize, uv_len: usize) -> (Vec<u8>, Vec<u8>, Arc<PlaneReturn>) {
        let y = Self::take_plane(&self.planes, &self.planes.y, y_len, &self.alloc_count);
        let uv = Self::take_plane(&self.planes, &self.planes.uv, uv_len, &self.alloc_count);
        (y, uv, Arc::clone(&self.planes))
    }

    /// Take one cached plane, growing/allocating only if its capacity cannot
    /// serve `len`. Runs on the output clock, so it never waits on the cache
    /// lock (a frame holder returning a plane may hold it): when the lock is
    /// busy a fresh plane is allocated (counted in `alloc_count` and
    /// `contended_leases`) and the cache is left as is. Poison is recovered to
    /// protect the output clock.
    fn take_plane(
        planes: &PlaneReturn,
        slot: &std::sync::Mutex<Vec<Vec<u8>>>,
        len: usize,
        counter: &AtomicU64,
    ) -> Vec<u8> {
        let mut plane = Self::take_spare(planes, slot, len, counter);
        plane.resize(len, 0);
        plane.fill(0);
        plane
    }

    // Contents and length are unspecified. Caller must initialize every byte.
    fn take_spare(
        planes: &PlaneReturn,
        slot: &std::sync::Mutex<Vec<Vec<u8>>>,
        len: usize,
        counter: &AtomicU64,
    ) -> Vec<u8> {
        let mut guard = match slot.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                planes.contended_leases.fetch_add(1, Ordering::Relaxed);
                counter.fetch_add(1, Ordering::Relaxed);
                return Vec::new();
            }
        };
        // Keep the spare list's own capacity for PLANE_SPARES entries so a
        // later return never grows it (one small allocation at warmup).
        if guard.capacity() < PLANE_SPARES {
            guard.reserve_exact(PLANE_SPARES);
        }
        let taken = guard.pop();
        drop(guard);
        let plane = taken.unwrap_or_default();
        if plane.capacity() < len {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        plane
    }
}

/// A memoized [`LutSet`] keyed on the SET of transfer characteristics currently
/// in play (canvas + tiles). The CPU compositor rebuilds the tables only when
/// that set changes (finding #5) instead of every tick; a stable run builds them
/// once. Owned by the persistent backend.
#[derive(Debug, Default)]
pub(crate) struct LutCache {
    /// The cached table set, valid iff `have`.
    luts: LutSet,
    /// The deduped transfer set `luts` was built for (compared order-independently).
    key: Vec<TransferCharacteristic>,
    /// Whether `luts`/`key` hold a built set yet.
    have: bool,
    /// Number of times the tables were (re)built — the counter the memoization
    /// test asserts stays at 1 for a stable transfer set.
    build_count: u64,
}

impl LutCache {
    /// The number of LUT (re)builds since construction.
    #[must_use]
    pub(crate) fn build_count(&self) -> u64 {
        self.build_count
    }

    /// Return the memoized [`LutSet`] for the transfer characteristics of the
    /// `canvas` and `tiles`, rebuilding only when that set differs from the cached
    /// one. The returned set is bit-identical to [`LutSet::for_transfers`] over the
    /// same transfers — dedup is first-seen and lookups are by transfer value, so
    /// the input order never matters — hence the composite output is unchanged.
    pub(crate) fn ensure(&mut self, canvas: CanvasColor, tiles: &[Tile<'_>]) -> &LutSet {
        // The steady-state check is allocation-free: the frame's transfer set is
        // compared against the cached one in place, and only a changed set builds
        // the deduped list (and the tables).
        if !self.have || !matches_transfer_set(&self.key, canvas, tiles) {
            let want = present_transfers(canvas, tiles);
            self.luts = LutSet::for_transfers(want.iter().copied());
            self.key = want;
            self.have = true;
            self.build_count = self.build_count.saturating_add(1);
        }
        &self.luts
    }
}

/// The deduped set (first-seen order) of transfer characteristics present across
/// the canvas and every tile — exactly the transfers [`LutSet::for_transfers`]
/// would table for one composite.
fn present_transfers(canvas: CanvasColor, tiles: &[Tile<'_>]) -> Vec<TransferCharacteristic> {
    let mut set: Vec<TransferCharacteristic> = Vec::with_capacity(tiles.len().saturating_add(1));
    push_unique(&mut set, canvas.transfer);
    for tile in tiles {
        push_unique(&mut set, tile.image.color().transfer);
    }
    set
}

/// Append `t` to `set` only if it is not already present (dedup, first-seen order).
fn push_unique(set: &mut Vec<TransferCharacteristic>, t: TransferCharacteristic) {
    if !set.contains(&t) {
        set.push(t);
    }
}

/// Whether the deduped list `key` equals, as a set, the transfers present across
/// `canvas` and `tiles` (the set [`present_transfers`] would build), without
/// allocating: every present transfer is in `key`, and every `key` entry is
/// present.
fn matches_transfer_set(
    key: &[TransferCharacteristic],
    canvas: CanvasColor,
    tiles: &[Tile<'_>],
) -> bool {
    let present = |t: &TransferCharacteristic| {
        canvas.transfer == *t || tiles.iter().any(|tile| tile.image.color().transfer == *t)
    };
    key.contains(&canvas.transfer)
        && tiles
            .iter()
            .all(|tile| key.contains(&tile.image.color().transfer))
        && key.iter().all(present)
}

/// Composite a back-to-front stack of [`Tile`]s onto a `canvas_w x canvas_h`
/// output, running the full fixed-order pipeline per pixel, and return the
/// tagged output NV12 image.
///
/// Pixels not covered by any tile take `background` (a linear canvas-gamut
/// color). Tiles are drawn in slice order (first = bottom); each tile is placed
/// 1:1 (no scaling — scaling is exercised by the math but a resampler is out of
/// scope for this reference) and clipped to the canvas. Per pixel the front
/// half ([`tile_yuv_to_canvas_linear`]) runs for each covering tile, the
/// premultiplied-alpha [`over`] operator folds them in linear light, then the
/// back half ([`canvas_linear_to_output_yuv`]) encodes the result.
///
/// # Errors
///
/// Returns [`Error::Geometry`] for non-even/zero canvas dimensions, or a color
/// error if a tile/canvas axis is unsupported/unresolved.
pub fn composite(
    canvas_w: u32,
    canvas_h: u32,
    canvas: CanvasColor,
    background: LinearRgba,
    tiles: &[Tile<'_>],
) -> Result<Nv12Image> {
    composite_with(canvas_w, canvas_h, canvas, background, tiles, true)
}

/// Composite as [`composite`], but with explicit control over whether the
/// per-pixel EOTF/OETF run through the lookup-table path (`use_lut == true`,
/// ADR-0022) or the un-LUT'd transcendental **oracle** (`use_lut == false`).
///
/// [`composite`] calls this with `use_lut == true`; the oracle path exists so
/// equivalence tests can render the same canvas both ways (the LUT must match
/// the oracle within `±1` code value). The pipeline **order** (invariant #8) is
/// identical on both paths — only the EOTF/OETF *evaluation* changes.
///
/// # Errors
///
/// Same as [`composite`].
pub fn composite_with(
    canvas_w: u32,
    canvas_h: u32,
    canvas: CanvasColor,
    background: LinearRgba,
    tiles: &[Tile<'_>],
    use_lut: bool,
) -> Result<Nv12Image> {
    let n_threads = auto_thread_count();
    composite_with_threads(
        canvas_w, canvas_h, canvas, background, tiles, use_lut, n_threads,
    )
}

/// The automatic worker count uses `available_parallelism` clamped to `[1, 8]`.
/// If the count is unavailable, it defaults to 1. The explicit
/// [`composite_with_threads`] argument has a separate `[1, 64]` clamp.
///
/// This is a local worker cap, not a reservation of CPUs for other pipeline
/// work: subtracting two penalizes small hosts and can impair CPU fallback.
pub(crate) fn auto_thread_count() -> usize {
    auto_thread_count_for(std::thread::available_parallelism().map_or(1, std::num::NonZero::get))
}

fn auto_thread_count_for(available: usize) -> usize {
    available.clamp(1, 8)
}

#[cfg(test)]
mod cpu_budget_tests {
    use super::auto_thread_count_for;
    use super::{composite_core, CanvasColor, LinearRgba, ScratchPool};
    use std::sync::atomic::Ordering;

    #[test]
    fn persistent_team_starts_only_at_warmup() -> crate::Result<()> {
        let mut pool = ScratchPool::default();
        let frame = |pool: &mut ScratchPool, workers, height| {
            composite_core(
                256,
                height,
                CanvasColor::default(),
                LinearRgba::opaque(0.2, 0.1, 0.7),
                &[],
                None,
                pool,
                workers,
            )
        };
        let held = frame(&mut pool, 1, 258)?;
        assert_eq!(pool.worker_starts.load(Ordering::Relaxed), 0);
        let warm = frame(&mut pool, 4, 258)?;
        assert_eq!(pool.worker_starts.load(Ordering::Relaxed), 4);
        for i in 0..256 {
            let workers = match i % 4 {
                0 => 3,
                1 => 4,
                2 => 7,
                _ => 1,
            };
            let height = if i % 5 == 0 { 256 } else { 258 };
            let current = frame(&mut pool, workers, height)?;
            assert_eq!(
                Some(current.y_plane()),
                held.y_plane().get(..current.y_plane().len())
            );
            assert_eq!(
                Some(current.uv_plane()),
                held.uv_plane().get(..current.uv_plane().len())
            );
        }
        assert_eq!(held.y_plane(), warm.y_plane());
        assert_eq!(held.uv_plane(), warm.uv_plane());
        assert_eq!(pool.worker_starts.load(Ordering::Relaxed), 4);
        Ok(())
    }

    #[test]
    fn worker_failure_joins_peers_and_team_recovers() -> crate::Result<()> {
        use super::{join_bands, Error};
        use std::sync::atomic::AtomicUsize;
        let mut pool = ScratchPool::default();
        let frame = |scratch: &mut ScratchPool| {
            composite_core(
                256,
                258,
                CanvasColor::default(),
                LinearRgba::TRANSPARENT,
                &[],
                None,
                scratch,
                4,
            )
        };
        let before = frame(&mut pool)?;
        let Some(team) = pool.team.as_ref() else {
            return Err(Error::Geometry("missing team".into()));
        };
        for earlier_error in [false, true] {
            let completed = AtomicUsize::new(0);
            let result = team.install(|| {
                join_bands(
                    0,
                    (4, 2),
                    "composite worker thread panicked",
                    &mut [0; 14],
                    &mut [0; 7],
                    &mut pool.bands,
                    &|index, _, _, _| {
                        completed.fetch_add(1, Ordering::Relaxed);
                        assert_ne!(index, 2, "injected worker panic");
                        if index == 0 && earlier_error {
                            return Err(Error::Geometry("first band".into()));
                        }
                        Ok(())
                    },
                )
            });
            let expected = if earlier_error {
                "first band"
            } else {
                "composite worker thread panicked"
            };
            assert!(matches!(result,Err(Error::Geometry(message)) if message==expected));
            assert_eq!(completed.load(Ordering::Relaxed), 4);
        }
        let after = frame(&mut pool)?;
        assert_eq!(before.y_plane(), after.y_plane());
        assert_eq!(before.uv_plane(), after.uv_plane());
        assert_eq!(pool.worker_starts.load(Ordering::Relaxed), 4);
        Ok(())
    }

    #[test]
    fn automatic_worker_count_clamps_to_supported_range() {
        for (available, expected) in [
            (0, 1),
            (1, 1),
            (2, 2),
            (3, 3),
            (4, 4),
            (8, 8),
            (9, 8),
            (64, 8),
        ] {
            assert_eq!(
                auto_thread_count_for(available),
                expected,
                "available={available}"
            );
        }
    }
}

/// Below this many canvas pixels the parallel dispatch overhead outweighs the win,
/// so the composite runs serially (also covers tiny placeholder/test canvases).
const PARALLEL_PIXEL_THRESHOLD: usize = 256 * 256;

/// Composite as [`composite_with`], but with an explicit worker-thread count.
///
/// The canvas is partitioned into **even-row-aligned bands** by chroma
/// row-pairs, so each worker owns whole UV rows of a disjoint `&mut` slice — the
/// split is race-free by construction (no shared mutable state on the data
/// plane) and the output is byte-identical regardless of `n_threads`, because
/// every band runs the identical deterministic per-pixel pipeline and rebases
/// the global row for tile addressing. `n_threads <= 1`, or a canvas below
/// [`PARALLEL_PIXEL_THRESHOLD`] pixels, renders serially.
///
/// `n_threads` is clamped to `[1, 64]` and to the number of chroma row-pairs
/// (`canvas_h / 2`) so a band is never empty.
///
/// # Errors
///
/// Same as [`composite_with`]; the first band error (in row order) is returned.
pub fn composite_with_threads(
    canvas_w: u32,
    canvas_h: u32,
    canvas: CanvasColor,
    background: LinearRgba,
    tiles: &[Tile<'_>],
    use_lut: bool,
    n_threads: usize,
) -> Result<Nv12Image> {
    // Build the transfer LUTs once per composite for exactly the transfers
    // present (tiles + canvas); empty when `use_lut` is false. Unsupported
    // transfers are absent and fall back to the oracle (same Err). This
    // free-function path builds them fresh each call (it has no persistent home);
    // the persistent backend memoizes them across ticks (finding #5,
    // [`crate::backend::CpuScratch`]).
    let luts = if use_lut {
        Some(LutSet::for_transfers(present_transfers(canvas, tiles)))
    } else {
        None
    };
    // A transient, single-use scratch pool for this call. The persistent backend
    // passes its own reused pool instead (finding #6).
    let mut pool = ScratchPool::default();
    composite_core(
        canvas_w,
        canvas_h,
        canvas,
        background,
        tiles,
        luts.as_ref(),
        &mut pool,
        n_threads,
    )
}

/// The shared composite kernel behind both the free [`composite_with_threads`]
/// (which passes freshly-built LUTs + a transient [`ScratchPool`]) and the
/// persistent [`crate::backend::CpuScratch`] (which passes its memoized LUTs +
/// its reused pool). Routing both through one body guarantees the pooled backend
/// is byte-for-byte the free-function oracle (pinned by
/// `tests/backend_select.rs::cpu_backend_matches_free_function_byte_for_byte`).
///
/// `luts` is `Some` for the LUT path (ADR-0022) and `None` for the transcendental
/// oracle; `pool` supplies the reusable per-band accumulator + coverage scratch
/// (finding #6); `n_threads` is the worker count (clamped, and irrelevant to the
/// output — the band split is byte-identical for any count).
///
/// # Errors
///
/// Same as [`composite_with_threads`].
#[allow(clippy::too_many_arguments)]
// reason: the public composite parameters plus the two injected resources (LUTs +
// scratch pool). A struct would only relocate the same fields and obscure that
// the pool is a `&mut` reused across calls.
pub(crate) fn composite_core(
    canvas_w: u32,
    canvas_h: u32,
    canvas: CanvasColor,
    background: LinearRgba,
    tiles: &[Tile<'_>],
    luts: Option<&LutSet>,
    pool: &mut ScratchPool,
    n_threads: usize,
) -> Result<Nv12Image> {
    if canvas_w == 0 || canvas_h == 0 || canvas_w % 2 != 0 || canvas_h % 2 != 0 {
        return Err(Error::Geometry(format!(
            "canvas dimensions must be positive and even (got {canvas_w}x{canvas_h})"
        )));
    }
    let w = usize::try_from(canvas_w)
        .map_err(|_| Error::Geometry("canvas width overflow".to_owned()))?;
    let h = usize::try_from(canvas_h)
        .map_err(|_| Error::Geometry("canvas height overflow".to_owned()))?;

    // Lease the output NV12 planes from the per-run CPU pool. The returned image
    // owns the vectors for its lifetime and gives them back on `Drop`; no bytes
    // alias across frames, and a warm steady run avoids per-tick plane allocation.
    let (mut y_plane, mut uv_plane, plane_return) =
        pool.lease_planes(w.saturating_mul(h), w.saturating_mul(h) / 2);

    // Total chroma row-pairs; clamp the worker count so no band is empty.
    let total_pairs = h / 2;
    let workers = n_threads.clamp(1, 64).min(total_pairs.max(1));

    if workers <= 1 || w.saturating_mul(h) < PARALLEL_PIXEL_THRESHOLD {
        // Serial path: one band covering the whole canvas.
        pool.ensure_bands(1);
        let ScratchPool {
            bands, alloc_count, ..
        } = pool;
        if let Some(band) = bands.get_mut(0) {
            composite_band(
                &mut y_plane,
                &mut uv_plane,
                w,
                0,
                canvas_h,
                (canvas_w, canvas_h),
                canvas,
                background,
                tiles,
                luts,
                band,
                alloc_count,
            )?;
        }
    } else {
        composite_parallel(
            &mut y_plane,
            &mut uv_plane,
            w,
            total_pairs,
            workers,
            (canvas_w, canvas_h),
            canvas,
            background,
            tiles,
            luts,
            pool,
        )?;
    }

    Nv12Image::new_pooled(
        canvas_w,
        canvas_h,
        y_plane,
        uv_plane,
        canvas.output_tag(),
        plane_return,
    )
}

/// Render the whole canvas with the **reference** (pixel-driven) kernel
/// ([`composite_band_reference`]) — the byte-exact oracle the tile-driven
/// production kernel ([`composite_band`]) is pinned against.
///
/// This is the original O(pixels × all-tiles) kernel, preserved verbatim so the
/// equivalence proptest can assert the optimized kernel is bit-identical. It is
/// **not** the production path (use [`composite`]); it is exposed only so tests
/// and benches can compare. The result is computed single-threaded so it never
/// depends on the band split being correct.
///
/// `use_lut` selects the LUT (`true`, ADR-0022) or transcendental-oracle
/// (`false`) EOTF/OETF evaluation, exactly as [`composite_with`].
///
/// # Errors
///
/// Same as [`composite_with_threads`].
#[doc(hidden)]
pub fn composite_reference(
    canvas_w: u32,
    canvas_h: u32,
    canvas: CanvasColor,
    background: LinearRgba,
    tiles: &[Tile<'_>],
    use_lut: bool,
) -> Result<Nv12Image> {
    if canvas_w == 0 || canvas_h == 0 || canvas_w % 2 != 0 || canvas_h % 2 != 0 {
        return Err(Error::Geometry(format!(
            "canvas dimensions must be positive and even (got {canvas_w}x{canvas_h})"
        )));
    }
    let w = usize::try_from(canvas_w)
        .map_err(|_| Error::Geometry("canvas width overflow".to_owned()))?;
    let h = usize::try_from(canvas_h)
        .map_err(|_| Error::Geometry("canvas height overflow".to_owned()))?;

    let luts = if use_lut {
        let mut transfers: Vec<TransferCharacteristic> = vec![canvas.transfer];
        for tile in tiles {
            transfers.push(tile.image.color().transfer);
        }
        Some(LutSet::for_transfers(transfers))
    } else {
        None
    };

    let mut y_plane = vec![0_u8; w * h];
    let mut uv_plane = vec![0_u8; w * h / 2];
    composite_band_reference(
        &mut y_plane,
        &mut uv_plane,
        w,
        0,
        canvas_h,
        (canvas_w, canvas_h),
        canvas,
        background,
        tiles,
        luts.as_ref(),
    )?;
    Nv12Image::new(canvas_w, canvas_h, y_plane, uv_plane, canvas.output_tag())
}

/// Fan the composite across up to `workers` jobs over even-row-aligned
/// bands. `total_pairs` is `canvas_h / 2`; each band owns `pairs_per_band`
/// chroma row-pairs (= `2 * pairs_per_band` luma rows) of a **disjoint** `&mut`
/// slice of the Y and UV planes, so there is no shared mutable state and the
/// borrow checker proves the split race-free. Returns the first band error in
/// row order (deterministic).
#[allow(clippy::too_many_arguments)]
// reason: the band slices plus the shared composite parameters; see
// `composite_band`. A struct would obscure the disjoint-`&mut` band ownership.
fn composite_parallel(
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    w: usize,
    total_pairs: usize,
    workers: usize,
    canvas_wh: (u32, u32),
    canvas: CanvasColor,
    background: LinearRgba,
    tiles: &[Tile<'_>],
    luts: Option<&LutSet>,
    pool: &mut ScratchPool,
) -> Result<()> {
    // Even split of chroma row-pairs across workers (ceil), so every band is the
    // same size except possibly the last — which is exactly what `chunks_mut`
    // produces. The number of resulting bands may be < `workers`.
    let pairs_per_band = total_pairs.div_ceil(workers.max(1)).max(1);
    let y_band_len = pairs_per_band * 2 * w; // 2 luma rows per chroma pair
    let uv_band_len = pairs_per_band * w; // 1 interleaved UV row per chroma pair

    // Fix the team at first parallel warmup. Changes in requested band
    // count repartition jobs, not the team. No process-global workers.
    if pool.team.is_none() {
        let builder = rayon_core::ThreadPoolBuilder::new()
            .num_threads(workers)
            .thread_name(|index| format!("cpu-band-{index}"));
        #[cfg(test)]
        let builder = {
            let starts = Arc::clone(&pool.worker_starts);
            builder.spawn_handler(move |thread| {
                std::thread::Builder::new().spawn(move || thread.run())?;
                starts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            })
        };
        pool.team = Some(
            builder
                .build()
                .map_err(|e| Error::Geometry(format!("composite worker startup: {e}")))?,
        );
    }
    pool.ensure_bands(workers);
    let ScratchPool {
        team: Some(team),
        bands,
        alloc_count,
        ..
    } = pool
    else {
        return Err(Error::Geometry("missing composite team".to_owned()));
    };
    // Reborrow the counter immutably so the shared reference is `Copy` into every
    // worker closure; only atomic increments occur concurrently.
    let alloc_count: &AtomicU64 = alloc_count;

    team.install(|| {
        join_bands(
            0,
            (y_band_len, uv_band_len),
            "composite worker thread panicked",
            y_plane,
            uv_plane,
            bands,
            &|band_index, band_y, band_uv, scratch| {
                // Global top row of this band (luma rows): band_index * band height.
                // `pairs_per_band * 2` luma rows per band; the band's own height is
                // derived from its (possibly shorter, final) slice length.
                let py_start = u32::try_from(band_index * pairs_per_band * 2).unwrap_or(u32::MAX);
                let band_h = u32::try_from(band_y.len() / w.max(1)).unwrap_or(0);
                composite_band(
                    band_y,
                    band_uv,
                    w,
                    py_start,
                    band_h,
                    canvas_wh,
                    canvas,
                    background,
                    tiles,
                    luts,
                    scratch,
                    alloc_count,
                )
            },
        )
    })
}

/// Split only at whole chroma bands. A short final band and surplus scratch
/// slots are both valid. Always finish both sides before returning errors.
pub(crate) fn join_bands<S: Send>(
    first: usize,
    lengths: (usize, usize),
    panic_message: &'static str,
    y: &mut [u8],
    uv: &mut [u8],
    scratch: &mut [S],
    draw: &(impl Fn(usize, &mut [u8], &mut [u8], &mut S) -> Result<()> + Sync),
) -> Result<()> {
    let (y_len, uv_len) = lengths;
    let mid = y.len().div_ceil(y_len) / 2;
    if mid == 0 {
        let slot = scratch
            .first_mut()
            .ok_or_else(|| Error::Geometry("missing band scratch".to_owned()))?;
        return std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| draw(first, y, uv, slot)))
            .unwrap_or_else(|_| Err(Error::Geometry(panic_message.to_owned())));
    }
    let (ya, yb) = y.split_at_mut(mid * y_len);
    let (ua, ub) = uv.split_at_mut(mid * uv_len);
    let (sa, sb) = scratch.split_at_mut(mid);
    let (left, right) = rayon_core::join(
        || join_bands(first, lengths, panic_message, ya, ua, sa, draw),
        || join_bands(first + mid, lengths, panic_message, yb, ub, sb, draw),
    );
    left.and(right)
}

/// Render the canvas rows `[py_start, py_start + band_h)` into band-local Y/UV
/// planes (`band_y` is `band_h` rows of `w` bytes; `band_uv` is `band_h/2` rows
/// of `w` bytes). The tile/canvas coordinate space is the **global** canvas;
/// `py_start` rebases the band-local row index to the global row used for tile
/// addressing.
///
/// This is the byte-exact **oracle** kernel: pixel-driven, testing every tile at
/// every band pixel. It is O(pixels × all-tiles) and is kept only as the
/// reference the tile-driven production [`composite_band`] is pinned against
/// (see [`composite_reference`]); the production path no longer uses it.
///
/// It runs the front half (`tile_yuv_to_canvas_linear`), the premultiplied
/// linear `over`, and the back half (`canvas_linear_to_output_yuv`) — via the
/// LUT when `luts` is `Some`, else the oracle.
#[allow(clippy::too_many_arguments)]
// reason: this is the internal band kernel; the arguments are the band slices
// plus the shared composite parameters. Grouping them into a struct would not
// reduce the surface and would obscure the disjoint-`&mut` band ownership that
// makes the parallel split race-free.
fn composite_band_reference(
    band_y: &mut [u8],
    band_uv: &mut [u8],
    w: usize,
    py_start: u32,
    band_h: u32,
    canvas_wh: (u32, u32),
    canvas: CanvasColor,
    background: LinearRgba,
    tiles: &[Tile<'_>],
    luts: Option<&LutSet>,
) -> Result<()> {
    let bg_premul = background.premultiplied();
    for py_local in 0..band_h {
        let py = py_start.saturating_add(py_local);
        for px in 0..u32::try_from(w).unwrap_or(u32::MAX) {
            // Fold the covering tiles back-to-front in linear light. Scene
            // groups (ADR-0113 §2) fold into two accumulators that merge at the
            // next `Top` layer (or the end of the list).
            let mut acc = bg_premul;
            let mut seg: Option<(PremulRgba, PremulRgba, SceneMerge)> = None;
            for tile in tiles {
                if tile.group == TileGroup::Top {
                    if let Some((o, i, merge)) = seg.take() {
                        acc = merge.apply(o, i, (px, py), canvas_wh);
                    }
                }
                let src = match tile_dst_offset(tile, px, py) {
                    Some((ddx, ddy)) => {
                        let chroma_ref = tile_chroma_ref(tile, luts)?;
                        tile_pixel(
                            tile,
                            ddx,
                            ddy,
                            (px, py),
                            canvas_wh,
                            canvas,
                            luts,
                            chroma_ref,
                        )?
                    }
                    None => None,
                };
                match tile.group {
                    TileGroup::Top => {
                        if let Some(src) = src {
                            acc = over(src, acc);
                        }
                    }
                    TileGroup::Scene { member, merge } => {
                        let (o, i, m) = seg.get_or_insert((acc, acc, merge));
                        *m = merge;
                        if let Some(src) = src {
                            if member != SceneMember::In {
                                *o = over(src, *o);
                            }
                            if member != SceneMember::Out {
                                *i = over(src, *i);
                            }
                        }
                    }
                }
            }
            if let Some((o, i, merge)) = seg {
                acc = merge.apply(o, i, (px, py), canvas_wh);
            }
            let straight = PremulRgba {
                r: acc.r,
                g: acc.g,
                b: acc.b,
                a: acc.a,
            }
            .unpremultiplied();
            let out = match luts {
                Some(lut) => {
                    lut.canvas_linear_to_output_yuv([straight.r, straight.g, straight.b], canvas)?
                }
                None => canvas_linear_to_output_yuv([straight.r, straight.g, straight.b], canvas)?,
            };
            write_pixel(band_y, band_uv, w, px, py_local, out);
        }
    }
    Ok(())
}

/// Render the canvas rows `[py_start, py_start + band_h)` into band-local Y/UV
/// planes — the **tile-driven** production kernel (the optimized replacement for
/// [`composite_band_reference`]). `band_y` is `band_h` rows of `w` bytes;
/// `band_uv` is `band_h/2` rows of `w` bytes. The tile/canvas coordinate space
/// is the **global** canvas; `py_start` rebases the band-local row index to the
/// global row used for tile addressing.
///
/// This is the single per-pixel pipeline used by both the serial path and the
/// parallel bands. It is **byte-identical** to [`composite_band_reference`] for
/// every tile stack (pinned by `tests/composite_tile_driven.rs`) but does
/// O(pixels + Σ tile-area-in-band) work instead of O(pixels × all-tiles):
///
/// 1. Encode the background straight color through the back half **once**
///    (killing the per-uncovered-pixel colour round-trip) and fill the entire
///    band with that constant.
/// 2. Fold each tile in slice order (back-to-front) into **only** the pixels in
///    its `rect ∩ band`, using the reused [`BandScratch`] accumulator: a pixel's
///    first touch this tick folds `over` the background constant, later touches
///    fold `over` the resident value. Each covered pixel therefore sees the
///    identical per-pixel fold sequence as the reference, in the identical order.
/// 3. Re-encode through the back half **only** the pixels at least one tile
///    touched, leaving the precomputed background constant for the rest.
///
/// Invariant #5 (NV12-throughout): the output stays NV12 and no per-*tile* RGBA
/// is materialised. The tile-driven fold holds a per-pixel premultiplied-linear
/// accumulator, but it is sized to the band's **covered row range**
/// ([`covered_row_span`]) — the even-row-aligned union of the rows any tile
/// touches — not the full band, and it is **reused from the pool** across ticks
/// rather than allocated per composite (finding #6). So even on the single-
/// threaded path (one full-canvas band) the scratch is `O(covered_rows × width)`,
/// grown only when a larger span is seen; a canvas with a few small tiles never
/// grows a full-frame buffer, and an all-background band touches the scratch not
/// at all. Coverage is a generation-stamped [`Coverage`] sentinel, so neither the
/// accumulator nor the coverage map is cleared per tick. Rows outside the span
/// keep the precomputed background constant the fill already wrote. The covered
/// span is even-row-aligned so a 2×2 chroma block never straddles its boundary
/// (NV12 chroma is 2×2 subsampled). Invariant #8 (fixed colour order) is
/// unchanged: the same front-half/`over`/back-half order runs; only the
/// *iteration* and the memory provenance changed.
#[allow(clippy::too_many_arguments)]
// reason: this is the internal band kernel; the arguments are the band slices
// plus the shared composite parameters. Grouping them into a struct would not
// reduce the surface and would obscure the disjoint-`&mut` band ownership that
// makes the parallel split race-free.
fn composite_band(
    band_y: &mut [u8],
    band_uv: &mut [u8],
    w: usize,
    py_start: u32,
    band_h: u32,
    canvas_wh: (u32, u32),
    canvas: CanvasColor,
    background: LinearRgba,
    tiles: &[Tile<'_>],
    luts: Option<&LutSet>,
    scratch: &mut BandScratch,
    alloc_count: &AtomicU64,
) -> Result<()> {
    let band_rows = usize::try_from(band_h).unwrap_or(0);
    if band_rows == 0 || w == 0 {
        return Ok(());
    }

    // 1. Background-encoded constant, computed ONCE (critic finding #3).
    let bg_premul = background.premultiplied();
    let bg_straight = PremulRgba {
        r: bg_premul.r,
        g: bg_premul.g,
        b: bg_premul.b,
        a: bg_premul.a,
    }
    .unpremultiplied();
    let bg_yuv = match luts {
        Some(lut) => {
            lut.canvas_linear_to_output_yuv([bg_straight.r, bg_straight.g, bg_straight.b], canvas)?
        }
        None => canvas_linear_to_output_yuv([bg_straight.r, bg_straight.g, bg_straight.b], canvas)?,
    };
    fill_band_solid(band_y, band_uv, w, band_rows, bg_yuv);

    // 2. Size the premultiplied accumulator to the band's COVERED row range
    //    (even-row-aligned union of every tile's rows ∩ band), not the full
    //    band — inv #5: the scratch is O(covered_rows × width), never the whole
    //    frame. Rows outside the span keep the background constant the fill
    //    wrote, so an all-background band allocates no accumulator at all.
    let span = if tiles.iter().any(|t| t.group != TileGroup::Top) {
        // A scene merge covers the whole band (see below).
        Some((0, band_rows))
    } else {
        covered_row_span(band_rows, py_start, tiles)
    };
    let Some((span_start, span_end)) = span else {
        return Ok(()); // no tile touches this band: it is all background
    };
    let span_rows = span_end.saturating_sub(span_start);
    let span_pixels = span_rows.saturating_mul(w);

    // 3. Borrow the per-run scratch for this band. `Coverage::begin` advances a
    //    generation sentinel (O(1), no clear); `acc` grows only at warmup. On a
    //    pixel's first touch this tick, `fold_tile_into_band` uses `bg_premul` as
    //    the destination before writing the fold result. On later touches it uses
    //    the resident accumulator. That is byte-for-byte the old
    //    `vec![bg_premul; span_pixels]` + `vec![false; span_pixels]` algorithm,
    //    without either per-tick allocation or full-span initialisation.
    let geom = BandGeom {
        w,
        span_start,
        span_rows,
        py_start,
        canvas_wh,
    };
    let (acc, covered) = fold_tiles(
        scratch,
        &geom,
        span_pixels,
        bg_premul,
        tiles,
        canvas,
        luts,
        alloc_count,
    )?;

    // 4. Re-encode through the back half ONLY the pixels a tile touched; the
    //    rest already hold the precomputed background constant.
    encode_covered_pixels(
        band_y, band_uv, w, span_start, span_rows, acc, covered, canvas, luts,
    )
}

/// Fold every tile into the band accumulator in slice order (step 3 of
/// [`composite_band`]). `Top` tiles fold `over` the main accumulator; a run of
/// scene-grouped tiles (ADR-0113 §2) folds into the pooled outgoing/incoming
/// accumulators and is merged into the main one at the next `Top` tile or the
/// end of the list. Returns the main accumulator and its coverage.
#[allow(clippy::too_many_arguments)]
// reason: the band scratch, geometry and the shared composite parameters.
fn fold_tiles<'s>(
    scratch: &'s mut BandScratch,
    geom: &BandGeom,
    span_pixels: usize,
    bg_premul: PremulRgba,
    tiles: &[Tile<'_>],
    canvas: CanvasColor,
    luts: Option<&LutSet>,
    alloc_count: &AtomicU64,
) -> Result<(&'s [PremulRgba], &'s Coverage)> {
    let grouped = tiles.iter().any(|t| t.group != TileGroup::Top);
    let BandScratch {
        acc,
        cover,
        scene_out,
        scene_in,
    } = scratch;
    let (acc, covered) = begin_main(acc, cover, span_pixels, alloc_count);
    if grouped {
        // A scene merge applies to every pixel of the band (a DIP colours
        // even pixels no grouped tile covers), so the pooled scene
        // accumulators span the whole band; they exist only while a
        // key-changing transition runs (ADR-0113 §2).
        grow_scene(scene_out, span_pixels, alloc_count);
        grow_scene(scene_in, span_pixels, alloc_count);
    }
    let mut seg: Option<SceneMerge> = None;
    for tile in tiles {
        match tile.group {
            TileGroup::Top => {
                if let Some(merge) = seg.take() {
                    merge_scenes(
                        geom,
                        acc,
                        covered,
                        bg_premul,
                        scene_out,
                        scene_in,
                        span_pixels,
                        merge,
                    );
                }
                fold_tile_into_band(geom, tile, canvas, luts, |idx, src| {
                    let base = if covered.is_covered(idx) {
                        acc.get(idx).copied().unwrap_or(bg_premul)
                    } else {
                        bg_premul
                    };
                    if let Some(slot) = acc.get_mut(idx) {
                        *slot = over(src, base);
                    }
                    covered.mark(idx);
                })?;
            }
            TileGroup::Scene { member, merge } => {
                if seg.is_none() {
                    // Both scenes start from what lies beneath.
                    for idx in 0..span_pixels {
                        let v = if covered.is_covered(idx) {
                            acc.get(idx).copied().unwrap_or(bg_premul)
                        } else {
                            bg_premul
                        };
                        if let Some(o) = scene_out.get_mut(idx) {
                            *o = v;
                        }
                        if let Some(i) = scene_in.get_mut(idx) {
                            *i = v;
                        }
                    }
                }
                seg = Some(merge);
                fold_tile_into_band(geom, tile, canvas, luts, |idx, src| {
                    if member != SceneMember::In {
                        if let Some(o) = scene_out.get_mut(idx) {
                            *o = over(src, *o);
                        }
                    }
                    if member != SceneMember::Out {
                        if let Some(i) = scene_in.get_mut(idx) {
                            *i = over(src, *i);
                        }
                    }
                })?;
            }
        }
    }
    if let Some(merge) = seg {
        merge_scenes(
            geom,
            acc,
            covered,
            bg_premul,
            scene_out,
            scene_in,
            span_pixels,
            merge,
        );
    }

    Ok((acc, covered))
}

/// The band-local **covered row range** `[start, end)` (half-open) of the rows
/// any tile in `tiles` touches within a band of `band_rows` rows whose global
/// top row is `py_start` — the extent the [`composite_band`] accumulator is
/// sized to. Returns [`None`] when no tile overlaps the band (the whole band is
/// background, so no accumulator is allocated).
///
/// The range is **even-row-aligned** (`start` floored to even, `end` ceiled to
/// even) and clamped to `[0, band_rows]`. Even alignment is load-bearing: NV12
/// chroma is 2×2 subsampled, so a 2×2 block must lie wholly inside or wholly
/// outside the accumulator (the back-half chroma write keys off the block's
/// bottom-right pixel — see [`encode_covered_pixels`]).
///
/// **Precondition:** `band_rows` is even. Every production caller honours this —
/// the band split keeps each band an even number of luma rows and the serial
/// path passes the validated-even `canvas_h` — so ceiling `end` to even never
/// truncates a touched row. (The `.min(band_rows)` clamp is defensive: for an
/// out-of-contract odd `band_rows` the returned `end` may be the odd
/// `band_rows`, which is the only safe in-bounds value.)
#[doc(hidden)]
#[must_use]
pub fn covered_row_span(
    band_rows: usize,
    py_start: u32,
    tiles: &[Tile<'_>],
) -> Option<(usize, usize)> {
    if band_rows == 0 {
        return None;
    }
    let band_top = i64::from(py_start);
    let band_bottom = band_top.saturating_add(i64::try_from(band_rows).unwrap_or(0)); // exclusive

    let mut min_local: Option<usize> = None;
    let mut max_local_excl: usize = 0;
    for tile in tiles {
        let ty0 = i64::from(tile.dst_y);
        // The tile occupies its DESTINATION rect (scale-at-composite), so the
        // covered rows span `dst_h`, not the source image height.
        let ty1 = ty0.saturating_add(i64::from(tile.eff_dst_h()));
        // The tile's global row range ∩ the band.
        let lo = ty0.max(band_top);
        let hi = ty1.min(band_bottom);
        if lo >= hi {
            continue; // disjoint from this band (or zero-height)
        }
        // Band-local, in-range by construction (both clamped to the band).
        let (Ok(local_lo), Ok(local_hi)) = (
            usize::try_from(lo - band_top),
            usize::try_from(hi - band_top),
        ) else {
            continue;
        };
        min_local = Some(min_local.map_or(local_lo, |m| m.min(local_lo)));
        max_local_excl = max_local_excl.max(local_hi);
    }

    let start_raw = min_local?;
    // Floor start to even, ceil end to even, clamp to the band.
    let start = start_raw & !1;
    let end = max_local_excl.saturating_add(1) & !1; // ceil to even
    let end = end.min(band_rows);
    if start >= end {
        return None;
    }
    Some((start, end))
}

/// The band geometry an accumulator covers: `span_rows` band-local rows from
/// band-local row `span_start` of a band whose global top row is `py_start`.
struct BandGeom {
    w: usize,
    span_start: usize,
    span_rows: usize,
    py_start: u32,
    /// The whole canvas `(width, height)` (a wipe mask is valid only for it).
    canvas_wh: (u32, u32),
}

/// Begin the main accumulator + coverage for a composite over `span_pixels`
/// (the prior `BandScratch::begin`, split so the scene accumulators can be
/// borrowed alongside).
fn begin_main<'s>(
    acc: &'s mut Vec<PremulRgba>,
    cover: &'s mut Coverage,
    span_pixels: usize,
    counter: &AtomicU64,
) -> (&'s mut [PremulRgba], &'s mut Coverage) {
    if acc.len() < span_pixels {
        acc.resize(span_pixels, PremulRgba::TRANSPARENT);
        counter.fetch_add(1, Ordering::Relaxed);
    }
    if cover.begin(span_pixels) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
    let acc = match acc.get_mut(..span_pixels) {
        Some(slice) => slice,
        None => &mut [], // unreachable after the resize above; total, no panic
    };
    (acc, cover)
}

/// Grow a pooled scene accumulator to `span_pixels` (grow-only, counted).
fn grow_scene(buf: &mut Vec<PremulRgba>, span_pixels: usize, counter: &AtomicU64) {
    if buf.len() < span_pixels {
        buf.resize(span_pixels, PremulRgba::TRANSPARENT);
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Close a scene segment: write `merge(out, in)` for every pixel of the span
/// into the main accumulator and mark it covered (ADR-0113 §2). A WIPE
/// merge reads its mask at each pixel's canvas position (K3).
#[allow(clippy::too_many_arguments)]
// reason: the band geometry, both scene accumulators and the main one.
fn merge_scenes(
    geom: &BandGeom,
    acc: &mut [PremulRgba],
    covered: &mut Coverage,
    bg_premul: PremulRgba,
    scene_out: &[PremulRgba],
    scene_in: &[PremulRgba],
    span_pixels: usize,
    merge: SceneMerge,
) {
    let w = geom.w.max(1);
    let row0 = u64::from(geom.py_start).saturating_add(u64::try_from(geom.span_start).unwrap_or(0));
    for idx in 0..span_pixels {
        let o = scene_out.get(idx).copied().unwrap_or(bg_premul);
        let i = scene_in.get(idx).copied().unwrap_or(bg_premul);
        // Canvas position of this accumulator pixel (bands split rows only).
        let px = u32::try_from(idx % w).unwrap_or(u32::MAX);
        let py = u32::try_from(row0.saturating_add(u64::try_from(idx / w).unwrap_or(0)))
            .unwrap_or(u32::MAX);
        if let Some(slot) = acc.get_mut(idx) {
            *slot = merge.apply(o, i, (px, py), geom.canvas_wh);
        }
        covered.mark(idx);
    }
}

/// A chroma-keyed tile's reference colour in its fill's tile-gamut linear
/// RGB ([`crate::key::chroma_reference_linear`], through `luts` exactly when
/// the pixels are); `None` for every other tile.
fn tile_chroma_ref(tile: &Tile<'_>, luts: Option<&LutSet>) -> Result<Option<[f32; 3]>> {
    match tile.key.as_ref().map(|k| k.kind) {
        // The same front half as the tile's pixels (review K7 MEDIA-1).
        Some(crate::key::KeyKind::Chroma { reference, .. }) => Ok(Some(
            crate::key::chroma_reference_linear(reference, tile.image.color(), luts)?,
        )),
        _ => Ok(None),
    }
}

/// One tile's premultiplied-linear source value at destination-rect offset
/// `(ddx, ddy)`: the fixed front half (#8 steps 1-4) and the coverage
/// `opacity × fill_alpha × wipe_mask(canvas_px) × key_mask × matte`
/// (ADR-0113 §3, ADR-0112 §3), premultiplied once. `chroma_ref` is the
/// tile's chroma reference in tile-gamut linear RGB ([`tile_chroma_ref`]),
/// `Some` exactly for a chroma-keyed tile.
/// `None` when the source sample is out of bounds (defensive).
#[allow(clippy::too_many_arguments)]
// reason: one pixel's context plus the tile's once-per-frame chroma reference.
fn tile_pixel(
    tile: &Tile<'_>,
    ddx: u32,
    ddy: u32,
    canvas_px: (u32, u32),
    canvas_wh: (u32, u32),
    canvas: CanvasColor,
    luts: Option<&LutSet>,
    chroma_ref: Option<[f32; 3]>,
) -> Result<Option<PremulRgba>> {
    // Scale-at-composite: map the destination-rect offset to the source
    // pixel (nearest-neighbour; identity when dst size == src size).
    let (sx, sy) = tile.src_pixel_for(ddx, ddy);
    let Some((y8, cb8, cr8)) = tile.image.sample(sx, sy) else {
        return Ok(None);
    };
    let color = tile.image.color();
    // A chroma key (ADR-C007 §3) measures its distance on the tile-gamut
    // linear RGB of steps 1-3; step 4 then runs on that same value, so the
    // order and the canvas-linear result are unchanged.
    let (lin, chroma) = match chroma_ref {
        Some(reference) => {
            let tile_lin = match luts {
                Some(lut) => lut.tile_yuv_to_tile_linear(y8, cb8, cr8, color)?,
                None => tile_yuv_to_tile_linear(y8, cb8, cr8, color)?,
            };
            let conv = primaries::convert_matrix(color.primaries, canvas.primaries)?;
            (
                primaries::apply(conv, tile_lin),
                Some((tile_lin, reference)),
            )
        }
        None => (
            match luts {
                Some(lut) => lut.tile_yuv_to_canvas_linear(y8, cb8, cr8, color, canvas)?,
                None => tile_yuv_to_canvas_linear(y8, cb8, cr8, color, canvas)?,
            },
            None,
        ),
    };
    // `unit` maps a NaN opacity (a keyer's weight rides it) to 0, so a bad
    // weight never poisons the layers beneath; finite values clamp as before.
    // The wipe mask (ADR-0112 §3) multiplies in at the same single premultiply.
    let mut a = crate::key::unit(tile.opacity)
        * tile_alpha(tile.image, sx, sy)
        * tile.mask_coverage(canvas_px.0, canvas_px.1, canvas_wh);
    if let Some(key) = &tile.key {
        // Post-range-expand fill Y (pipeline step 1) for a luma self key.
        let fill_y = range::expand_luma(y8, range::require_resolved(tile.image.color().range)?);
        a *= key_factor(
            key,
            sx,
            sy,
            ddx,
            ddy,
            tile.eff_dst_w(),
            tile.eff_dst_h(),
            fill_y,
            chroma,
        )?;
    }
    Ok(Some(
        LinearRgba {
            r: lin[0],
            g: lin[1],
            b: lin[2],
            a,
        }
        .premultiplied(),
    ))
}

/// Visit one tile's `rect ∩ accumulator-span`, calling `fold(idx, src)` with
/// the accumulator index and the tile's premultiplied source value for each
/// pixel. Only the pixels inside the tile's clipped destination rect are
/// visited — the tile-driven inner loop (vs. the reference's
/// per-pixel-all-tiles scan).
fn fold_tile_into_band(
    geom: &BandGeom,
    tile: &Tile<'_>,
    canvas: CanvasColor,
    luts: Option<&LutSet>,
    mut fold: impl FnMut(usize, PremulRgba),
) -> Result<()> {
    let w = geom.w;
    // Global top/bottom (exclusive) of the accumulator's covered span.
    let band_top = i64::from(geom.py_start);
    let span_top = band_top.saturating_add(i64::try_from(geom.span_start).unwrap_or(0));
    let span_bottom = span_top.saturating_add(i64::try_from(geom.span_rows).unwrap_or(0)); // exclusive
    let w_i64 = i64::try_from(w).unwrap_or(i64::MAX);

    let dst_x = i64::from(tile.dst_x);
    let dst_y = i64::from(tile.dst_y);
    // The tile occupies its DESTINATION rect; the source is scaled into it
    // (scale-at-composite). The rect extent is `dst_w`/`dst_h`, not the source
    // image size — they coincide for a 1:1 tile.
    let tile_w = i64::from(tile.eff_dst_w());
    let tile_h = i64::from(tile.eff_dst_h());

    // Global x range covered: [dst_x, dst_x + tile_w) ∩ [0, w).
    let gx0 = dst_x.max(0);
    let gx1 = dst_x.saturating_add(tile_w).min(w_i64);
    // Global y range covered: [dst_y, dst_y + tile_h) ∩ [span_top, span_bottom).
    let gy0 = dst_y.max(span_top);
    let gy1 = dst_y.saturating_add(tile_h).min(span_bottom);
    if gx0 >= gx1 || gy0 >= gy1 {
        return Ok(()); // disjoint from the accumulator span (or fully off-canvas)
    }

    // The chroma reference, converted once for the tile (not per pixel).
    let chroma_ref = tile_chroma_ref(tile, luts)?;
    let mut gy = gy0;
    while gy < gy1 {
        // Accumulator-local row + the destination-rect-local row offset `ddy`.
        // Both ranges are derived from the same clip, so the conversions below
        // are in-range by construction.
        let (Ok(acc_row), Ok(ddy)) = (usize::try_from(gy - span_top), u32::try_from(gy - dst_y))
        else {
            break;
        };
        let row_base = acc_row.saturating_mul(w);
        let mut gx = gx0;
        while gx < gx1 {
            // Bands split only rows, so the band-local column == global x; `ddx`
            // is the destination-rect-local column offset.
            let (Ok(col), Ok(ddx)) = (usize::try_from(gx), u32::try_from(gx - dst_x)) else {
                gx += 1;
                continue;
            };
            // Canvas pixel for the wipe mask (bands split rows only).
            let canvas_px = (
                u32::try_from(gx).unwrap_or(0),
                u32::try_from(gy).unwrap_or(0),
            );
            if let Some(src) = tile_pixel(
                tile,
                ddx,
                ddy,
                canvas_px,
                geom.canvas_wh,
                canvas,
                luts,
                chroma_ref,
            )? {
                fold(row_base + col, src);
            }
            gx += 1;
        }
        gy += 1;
    }
    Ok(())
}

/// Encode the back half (`canvas_linear_to_output_yuv`) for ONLY the band pixels
/// a tile touched, writing into the band Y/UV planes (uncovered pixels keep the
/// precomputed background constant the fill wrote). The accumulator covers
/// `span_rows` band-local rows starting at band-local row `span_start`; each
/// accumulator row `r` maps to band-local row `span_start + r`.
///
/// Y is per-pixel independent: write the encoded luma of every covered pixel.
/// Chroma is 4:2:0, and the reference's `write_pixel` writes the same UV slot
/// for all 4 pixels of a 2×2 block in raster order — so a block's final chroma
/// is whatever its **bottom-right** pixel (band-local row odd, col odd, the last
/// written) produced. We reproduce that exactly: write a block's chroma only
/// when its bottom-right pixel is covered (an uncovered bottom-right pixel would
/// re-emit the background chroma the fill already wrote — identical). This keeps
/// chroma byte-identical to the reference's last-writer-wins without re-encoding
/// uncovered pixels. `span_start` is even, so a band-local row's block parity
/// equals its accumulator row's parity and no 2×2 block straddles the span.
#[allow(clippy::too_many_arguments)]
// reason: the band slices + geometry + accumulator/coverage + shared composite
// parameters; a struct would not shrink the surface.
fn encode_covered_pixels(
    band_y: &mut [u8],
    band_uv: &mut [u8],
    w: usize,
    span_start: usize,
    span_rows: usize,
    acc: &[PremulRgba],
    covered: &Coverage,
    canvas: CanvasColor,
    luts: Option<&LutSet>,
) -> Result<()> {
    for acc_row in 0..span_rows {
        let row_base = acc_row.saturating_mul(w);
        // Band-local row this accumulator row writes to.
        let Ok(row_u32) = u32::try_from(span_start.saturating_add(acc_row)) else {
            break;
        };
        let row_is_block_bottom = (span_start.saturating_add(acc_row)) % 2 == 1;
        for col in 0..w {
            let idx = row_base + col;
            if !covered.is_covered(idx) {
                continue;
            }
            let Some(&p) = acc.get(idx) else {
                continue;
            };
            let straight = PremulRgba {
                r: p.r,
                g: p.g,
                b: p.b,
                a: p.a,
            }
            .unpremultiplied();
            let out = match luts {
                Some(lut) => {
                    lut.canvas_linear_to_output_yuv([straight.r, straight.g, straight.b], canvas)?
                }
                None => canvas_linear_to_output_yuv([straight.r, straight.g, straight.b], canvas)?,
            };
            let Ok(col_u32) = u32::try_from(col) else {
                continue;
            };
            // Always write this pixel's luma.
            write_luma(band_y, w, col_u32, row_u32, out[0]);
            // Write chroma only for the bottom-right pixel of a 2×2 block — the
            // last writer in the reference's raster order.
            if row_is_block_bottom && col % 2 == 1 {
                write_chroma(band_uv, w, col_u32, row_u32, out[1], out[2]);
            }
        }
    }
    Ok(())
}

/// Fill an entire band's Y and interleaved UV planes with one solid output
/// `(y, cb, cr)` — the precomputed background constant (`band_rows` luma rows of
/// `w` bytes; `band_rows/2` interleaved UV rows of `w` bytes).
fn fill_band_solid(
    band_y: &mut [u8],
    band_uv: &mut [u8],
    w: usize,
    band_rows: usize,
    yuv: [u8; 3],
) {
    let y_len = band_rows.saturating_mul(w);
    if let Some(slice) = band_y.get_mut(..y_len.min(band_y.len())) {
        slice.fill(yuv[0]);
    }
    let uv_rows = band_rows / 2;
    let uv_len = uv_rows.saturating_mul(w);
    if let Some(slice) = band_uv.get_mut(..uv_len.min(band_uv.len())) {
        for pair in slice.chunks_exact_mut(2) {
            if let [cb, cr] = pair {
                *cb = yuv[1];
                *cr = yuv[2];
            }
        }
    }
}

/// Map a canvas pixel to its **destination-rect offset** `(ddx, ddy)` in the
/// tile, or [`None`] if the pixel is outside the tile's destination rectangle.
/// [`Tile::src_pixel_for`] then maps the offset to the source pixel.
///
/// The destination rect is `[dst_x, dst_x + dst_w) × [dst_y, dst_y + dst_h)`; a
/// pixel inside it maps to a source pixel via nearest-neighbour scaling
/// ([`Tile::src_pixel_for`]). When `dst_w`/`dst_h` equal the source size this is
/// the identity, so a 1:1 tile is byte-for-byte the prior behaviour.
fn tile_dst_offset(tile: &Tile<'_>, px: u32, py: u32) -> Option<(u32, u32)> {
    let ddx = px.checked_sub(tile.dst_x)?;
    let ddy = py.checked_sub(tile.dst_y)?;
    if ddx >= tile.eff_dst_w() || ddy >= tile.eff_dst_h() {
        return None;
    }
    Some((ddx, ddy))
}

/// Write one output pixel's `(y, cb, cr)` into the NV12 planes. Chroma is
/// written for every pixel (last-writer-wins within a 2x2 block, matching the
/// reference's nearest-neighbour model). Used by the reference (oracle) kernel;
/// the tile-driven kernel splits this into [`write_luma`] + [`write_chroma`].
fn write_pixel(y_plane: &mut [u8], uv_plane: &mut [u8], w: usize, px: u32, py: u32, yuv: [u8; 3]) {
    write_luma(y_plane, w, px, py, yuv[0]);
    write_chroma(uv_plane, w, px, py, yuv[1], yuv[2]);
}

/// Write one output pixel's luma into the Y plane (a no-op if out of bounds).
fn write_luma(y_plane: &mut [u8], w: usize, px: u32, py: u32, y: u8) {
    let (Ok(xi), Ok(yi)) = (usize::try_from(px), usize::try_from(py)) else {
        return;
    };
    if let Some(slot) = y_plane.get_mut(yi * w + xi) {
        *slot = y;
    }
}

/// Write one output pixel's chroma into the interleaved Cb/Cr plane at the 2×2
/// block containing `(px, py)` (a no-op if out of bounds). The reference's
/// nearest-neighbour model writes the same UV slot for every pixel of the block;
/// the tile-driven kernel calls this only for the block's bottom-right pixel so
/// the result matches the reference's last-writer-wins exactly.
fn write_chroma(uv_plane: &mut [u8], w: usize, px: u32, py: u32, cb: u8, cr: u8) {
    let (Ok(xi), Ok(yi)) = (usize::try_from(px), usize::try_from(py)) else {
        return;
    };
    let cx = xi / 2;
    let cy = yi / 2;
    let uv_index = (cy * w) + (cx * 2);
    if let Some(slot) = uv_plane.get_mut(uv_index) {
        *slot = cb;
    }
    if let Some(slot) = uv_plane.get_mut(uv_index + 1) {
        *slot = cr;
    }
}

#[cfg(test)]
mod alpha_pool_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    fn image() -> Nv12Image {
        Nv12Image::solid(4, 2, 16, 128, 128, ColorInfo::default()).unwrap()
    }

    /// PB-4: the clock thread can drop the last reference to a frame with
    /// alpha while the player holds the pool lock. The return path must not
    /// wait on that lock (invariants #1/#10): it drops the plane instead.
    #[test]
    fn dropping_an_alpha_image_never_waits_on_a_held_pool_lock() {
        let pool = Arc::new(AlphaPlanePool::default());
        let leased = pool.attach(image(), &[7; 8]).unwrap();
        // The "player" holds the pool lock for the whole drop.
        let guard = pool.spare.lock().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let clock = std::thread::spawn(move || {
            drop(leased);
            done_tx.send(()).unwrap();
        });
        // Generous bound: a blocking return would never finish while the
        // guard is held, a non-blocking one finishes in microseconds.
        let finished = done_rx.recv_timeout(Duration::from_secs(10)).is_ok();
        drop(guard);
        clock.join().unwrap();
        assert!(finished, "Nv12Image::drop blocked on the held pool lock");
        // The contended plane was freed, not pooled: the pool stays bounded.
        assert_eq!(pool.retained(), 0);
        assert_eq!(pool.contended_drops(), 1);
        // An uncontended return still pools it.
        drop(pool.attach(image(), &[1; 8]).unwrap());
        assert_eq!(pool.retained(), 1);
        assert_eq!(pool.contended_drops(), 1);
    }

    /// PB-4: `attach_with` never holds the pool lock while `fill` runs, so a
    /// frame returned during a (long) copy/scale/extract is pooled.
    #[test]
    fn attach_with_does_not_hold_the_lock_across_fill() {
        let pool = Arc::new(AlphaPlanePool::default());
        let first = pool.attach(image(), &[3; 8]).unwrap();
        let mut slot = Some(first);
        let second = pool
            .attach_with(image(), |plane| {
                // Returned mid-fill (another holder lets go of a frame).
                drop(slot.take());
                plane.fill(9);
                Ok(())
            })
            .unwrap();
        assert_eq!(pool.contended_drops(), 0, "fill ran under the pool lock");
        assert_eq!(pool.retained(), 1);
        assert_eq!(second.alpha_plane(), Some(&[9; 8][..]));
    }
}

#[cfg(test)]
mod plane_return_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// Generous bound: a blocking path never finishes while the lock is held
    /// (the guard outlives the wait), a non-blocking one in microseconds.
    const BOUND: Duration = Duration::from_secs(10);

    fn leased(pool: &ScratchPool) -> Nv12Image {
        let (y, uv, back) = pool.lease_planes(8, 4);
        Nv12Image::new_pooled(4, 2, y, uv, ColorInfo::default(), back).unwrap()
    }

    fn spares(slot: &std::sync::Mutex<Vec<Vec<u8>>>) -> usize {
        slot.lock().unwrap().len()
    }

    /// R3 round 2 #3: the clock (or any last holder) drops a pooled canvas
    /// while another thread holds the Y, then the UV, cache lock. The drop
    /// completes without waiting and the contended plane is freed, not
    /// cached; the other plane still returns to its cache.
    #[test]
    fn dropping_a_pooled_canvas_never_waits_on_a_held_cache_lock() {
        let pool = ScratchPool::default();
        // Both canvases are leased before either drop, so neither lease
        // reuses a plane the other's drop returned.
        let images = [leased(&pool), leased(&pool)];
        let cases = [(&pool.planes.y, "y"), (&pool.planes.uv, "uv")];
        for (image, (held, name)) in images.into_iter().zip(cases) {
            let before = pool.planes.contended_returns.load(Ordering::Relaxed);
            let guard = held.lock().unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            let clock = std::thread::spawn(move || {
                drop(image);
                done_tx.send(()).unwrap();
            });
            let finished = done_rx.recv_timeout(BOUND).is_ok();
            drop(guard);
            clock.join().unwrap();
            assert!(finished, "Nv12Image::drop blocked on the held {name} lock");
            assert_eq!(
                pool.planes.contended_returns.load(Ordering::Relaxed),
                before + 1,
                "{name}: the contended plane is freed and counted"
            );
        }
        // Each plane kind was contended once and returned once: one spare
        // each, the cache never exceeds its cap.
        assert_eq!(spares(&pool.planes.y), 1);
        assert_eq!(spares(&pool.planes.uv), 1);
    }

    /// R3 round 2 #3: the clock leases output planes while a frame holder
    /// holds a cache lock. The lease completes without waiting by allocating
    /// a fresh plane (counted), and leaves the cache untouched.
    #[test]
    fn leasing_planes_never_waits_on_a_held_cache_lock() {
        let pool = ScratchPool::default();
        drop(leased(&pool)); // one spare of each kind cached
        let warm = pool.alloc_count();
        for (held, name) in [(&pool.planes.y, "y"), (&pool.planes.uv, "uv")] {
            let guard = held.lock().unwrap();
            let (done_tx, done_rx) = mpsc::channel();
            let finished = std::thread::scope(|s| {
                let clock = s.spawn(|| {
                    let (y, uv, back) = pool.lease_planes(8, 4);
                    done_tx.send(()).unwrap();
                    (y, uv, back)
                });
                let finished = done_rx.recv_timeout(BOUND).is_ok();
                drop(guard);
                let (y, uv, back) = clock.join().unwrap();
                assert_eq!((y.len(), uv.len()), (8, 4), "{name}: full-size planes");
                assert!(y.iter().chain(&uv).all(|&b| b == 0), "{name}: zeroed");
                drop(Nv12Image::new_pooled(4, 2, y, uv, ColorInfo::default(), back).unwrap());
                finished
            });
            assert!(finished, "lease_planes blocked on the held {name} lock");
        }
        assert_eq!(pool.planes.contended_leases.load(Ordering::Relaxed), 2);
        assert_eq!(
            pool.alloc_count(),
            warm + 2,
            "each contended lease is one allocation"
        );
        // Bounded: the extra planes came back into a capped cache.
        assert!(spares(&pool.planes.y) <= PLANE_SPARES);
        assert!(spares(&pool.planes.uv) <= PLANE_SPARES);
        // Uncontended, the cache serves the next lease with no allocation.
        drop(leased(&pool));
        assert_eq!(pool.alloc_count(), warm + 2);
    }
}

#[cfg(test)]
mod transfer_set_tests {
    #![allow(clippy::unwrap_used)]

    use super::{matches_transfer_set, present_transfers, CanvasColor, Nv12Image, Tile};
    use multiview_core::color::{
        ColorInfo, ColorPrimaries, ColorRange, MatrixCoefficients, TransferCharacteristic as T,
    };

    fn img(transfer: T) -> Nv12Image {
        let color = ColorInfo {
            primaries: ColorPrimaries::Bt709,
            transfer,
            matrix: MatrixCoefficients::Bt709,
            range: ColorRange::Limited,
        };
        Nv12Image::solid(2, 2, 128, 128, 128, color).unwrap()
    }

    /// The allocation-free check agrees with set equality against the list
    /// `present_transfers` builds, for every key and frame drawn from a small
    /// universe (review A-1 round 2).
    #[test]
    fn matches_transfer_set_equals_set_equality_with_present_transfers() {
        let all = [T::Bt709, T::Pq, T::Hlg, T::Srgb];
        let imgs: Vec<Nv12Image> = all.iter().map(|&t| img(t)).collect();
        let canvas = CanvasColor::default();
        // Every subset of tiles (as a frame) against every subset-derived key.
        for frame_mask in 0_u32..16 {
            let tiles: Vec<Tile<'_>> = (0..4)
                .filter(|i| frame_mask & (1 << i) != 0)
                .map(|i| Tile::placed(&imgs[i], 0, 0, 1.0))
                .collect();
            let want = present_transfers(canvas, &tiles);
            for key_mask in 0_u32..16 {
                let key_tiles: Vec<Tile<'_>> = (0..4)
                    .filter(|i| key_mask & (1 << i) != 0)
                    .map(|i| Tile::placed(&imgs[i], 0, 0, 1.0))
                    .collect();
                let mut key = present_transfers(canvas, &key_tiles);
                key.reverse(); // order never matters
                let expected = key.len() == want.len() && key.iter().all(|t| want.contains(t));
                assert_eq!(
                    matches_transfer_set(&key, canvas, &tiles),
                    expected,
                    "frame {frame_mask:04b} key {key_mask:04b}"
                );
            }
        }
        assert!(
            !matches_transfer_set(&[], canvas, &[]),
            "an empty key never matches"
        );
    }
}

#[cfg(test)]
#[test]
fn publication_identity_changes_before_nv12_or_alpha_mutation() -> Result<()> {
    let color = CanvasColor::default().output_tag();
    let original = Nv12Image::solid(8, 8, 80, 128, 128, color)?;
    let distinct = Nv12Image::solid(8, 8, 80, 128, 128, color)?;
    let mut clone = original.clone();
    assert_ne!(distinct.publication_id(), original.publication_id());
    assert_eq!(clone.publication_id(), original.publication_id());
    let id = clone.publication_id();
    let (y, uv) = clone.planes_mut();
    y.fill(120);
    uv.fill(130);
    assert_ne!(clone.publication_id(), id);
    assert_eq!(original.publication_id(), id);
    assert!(original.y_plane().iter().all(|&p| p == 80));
    let pool = Arc::new(AlphaPlanePool::default());
    let id = clone.publication_id();
    let clone = pool.attach(clone, &[128; 64])?;
    assert_ne!(clone.publication_id(), id);
    let id = clone.publication_id();
    let clone = pool.attach_with(clone, |alpha| {
        alpha.fill(255);
        Ok(())
    })?;
    assert_ne!(clone.publication_id(), id);
    Ok(())
}
