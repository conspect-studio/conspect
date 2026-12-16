//! The wgpu [`GpuCompositor`]: NV12 tiles in, fixed-order pipeline on the GPU,
//! NV12 canvas out.
//!
//! Two compute passes mirror the CPU reference's two halves of the fixed color
//! order (invariant #8):
//!
//! 1. **composite** — upload each tile's NV12 (Y plane R8, interleaved UV plane
//!    Rg8) into a texture array, then per canvas pixel run range-expand ->
//!    YUV->RGB -> linearize -> primaries convert -> premultiplied-alpha blend in
//!    a linear `Rgba16Float` canvas. NV12+A tiles (ADR-0058) also upload their
//!    straight full-resolution alpha into a pooled `R8` texture-array (one layer
//!    per alpha tile only); the shader multiplies it into the tile opacity at
//!    the single premultiply step, so alpha is premultiplied exactly once.
//! 2. **encode** — per canvas pixel run canvas OETF -> RGB->YUV -> range
//!    compress, writing an `R8` Y plane and a half-res `Rg8` interleaved UV
//!    plane, read back as an [`Nv12Image`] (invariant #5: stays NV12).
//!
//! Tiles are scaled into their destination rect with the same nearest-neighbour
//! mapping as the CPU reference (`Tile::scaled` / scale-at-composite, RT-6 /
//! ADR-0034); a 1:1 tile (`dst` size == source size) reduces to the identity
//! placement, matching the CPU oracle in geometry. The SSIM/PSNR check covers the
//! GPU's f32 / transcendental drift.

use std::num::NonZeroU64;
use std::time::{Duration, Instant};

use bytemuck::Zeroable;
use multiview_core::traits::{BackendKind, Compositor};

use crate::blend::LinearRgba;
use crate::error::{Error, Result};
use crate::gpu::device::GpuContext;
use crate::gpu::pool::{self, CachedBuffer, Dim2, Dim3, SurfacePool};
use crate::gpu::shader::{composite_wgsl, encode_wgsl};
use crate::gpu::uniforms::{CompositeUniforms, EncodeUniforms, KeyParams, TileParams};
use crate::pipeline::{CanvasColor, Nv12Image, Tile};
use crate::readback::{PendingReadback, ReadbackGate, ReadbackPoll};

/// Hard cap on tiles per composite, sizing the tile texture array and storage
/// buffer. Bounded by design (data-plane memory is fixed, never per-frame).
pub const MAX_TILES: u32 = 64;

/// Layer count of the overlay image-texture array (one per resident
/// premultiplied bitmap cue). Bounded by design (data-plane memory is fixed,
/// never per-frame; ADR-E005). Clamped to
/// [`crate::overlay::gpu_image::MAX_IMAGE_LAYERS`] by the cache.
#[cfg(feature = "overlay")]
pub const OVERLAY_IMAGE_LAYERS: u32 = 16;

/// Per-layer max extent (width = height) of the persistent overlay image
/// texture-array, allocated **once** at construction. A cue larger than this in
/// either dimension is dropped (held last-good) rather than growing the
/// allocation per frame — bounded data-plane memory (ADR-E005). 1024 covers a
/// full-width caption band at common canvas sizes.
#[cfg(feature = "overlay")]
pub const OVERLAY_IMAGE_MAX_DIM: u32 = 1024;

/// A GPU-resident NV12 multiview compositor.
///
/// Owns the device, the two compute pipelines, and their static bind-group
/// layouts. The run-stable per-tick surfaces (the linear canvas, tile arrays,
/// NV12 output planes, readback + uniform/storage buffers) live in a
/// [`SurfacePool`] allocated **once** at first-frame sizing and **reused** every
/// tick — never freed and reallocated per frame (EFF-0, safety rule §5). A
/// dimension change (a rare resize) recreates the affected surface; steady
/// state allocates nothing. Construct with [`GpuCompositor::new`], which fails
/// gracefully (no panic) when there is no GPU.
#[derive(Debug)]
pub struct GpuCompositor {
    ctx: GpuContext,
    composite_pipeline: wgpu::ComputePipeline,
    composite_layout: wgpu::BindGroupLayout,
    encode_pipeline_y: wgpu::ComputePipeline,
    encode_pipeline_uv: wgpu::ComputePipeline,
    encode_layout: wgpu::BindGroupLayout,
    /// The run-stable surface pool (reused per tick, never reallocated per
    /// frame). Behind a `Mutex` for interior mutability: `composite` takes
    /// `&self` (so the trait object stays shareable), but the pool is mutated to
    /// grow/refit a surface on the rare resize. The lock is held only for the
    /// synchronous duration of one composite — never across an `.await` — so it
    /// cannot back-pressure the engine (invariant #10).
    pool: std::sync::Mutex<SurfacePool>,
    /// The overlay sub-pass + its content-keyed image-texture cache, compiled
    /// once and reused (the cache holds the upload-once bookkeeping across
    /// ticks). Present only with the `overlay` feature.
    #[cfg(feature = "overlay")]
    overlay: std::sync::Mutex<OverlayResources>,
    /// The bounded-readback state machine (issue #395): the per-frame deadline,
    /// the held stalled readback, and the miss counter. Never waits longer than
    /// the deadline; never waits at all while a readback is stalled.
    readback: ReadbackGate<WgpuReadback>,
}

/// State of one readback buffer's `map_async`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MapState {
    /// The map callback has not fired yet (the buffer must not be reused).
    Pending,
    /// Mapped: readable, must be unmapped before reuse.
    Mapped,
    /// The map failed or its callback was dropped.
    Failed,
}

/// One plane's in-flight map.
#[derive(Debug)]
struct PlaneMap {
    buffer: wgpu::Buffer,
    rx: std::sync::mpsc::Receiver<std::result::Result<(), wgpu::BufferAsyncError>>,
    state: MapState,
}

impl PlaneMap {
    /// Request the map of the whole `buffer` (the callback only sends; it
    /// never blocks and tolerates a dropped receiver).
    fn start(buffer: &wgpu::Buffer) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        Self {
            buffer: buffer.clone(),
            rx,
            state: MapState::Pending,
        }
    }

    /// Non-blocking check of the map callback.
    fn check(&mut self) {
        if self.state != MapState::Pending {
            return;
        }
        match self.rx.try_recv() {
            Ok(Ok(())) => self.state = MapState::Mapped,
            Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.state = MapState::Failed;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
}

/// The Y + UV readback of one submission, polled by the [`ReadbackGate`]
/// with bounded `device.poll` waits only.
#[derive(Debug)]
struct WgpuReadback {
    device: wgpu::Device,
    submission: Option<wgpu::SubmissionIndex>,
    planes: [PlaneMap; 2],
}

impl PendingReadback for WgpuReadback {
    fn poll(&mut self, wait: Option<Duration>) -> ReadbackPoll {
        // Bounded: `Wait` carries an explicit timeout (never `None`), and a
        // zero budget is a non-blocking `Poll`.
        let poll_type = match wait {
            Some(timeout) if !timeout.is_zero() => wgpu::PollType::Wait {
                submission_index: self.submission.clone(),
                timeout: Some(timeout),
            },
            _ => wgpu::PollType::Poll,
        };
        let polled = self.device.poll(poll_type);
        for plane in &mut self.planes {
            plane.check();
        }
        if self.planes.iter().all(|p| p.state == MapState::Mapped) {
            return ReadbackPoll::Ready;
        }
        if self.planes.iter().any(|p| p.state == MapState::Failed) {
            // A map fails at once on a lost device, and the bounded `Wait`
            // above returns early (a submission index the lost device never
            // accepted), so the device-lost callback would never run. One
            // non-blocking `Poll` lets wgpu run its maintenance and report the
            // loss (issue #415). Its result is not needed: the frame failed.
            let _ = self.device.poll(wgpu::PollType::Poll);
            return ReadbackPoll::Failed("readback buffer map failed".to_owned());
        }
        match polled {
            Ok(_) | Err(wgpu::PollError::Timeout) => ReadbackPoll::Pending,
            Err(e) => ReadbackPoll::Failed(format!("device poll failed: {e}")),
        }
    }

    fn outstanding(&self) -> bool {
        self.planes.iter().any(|p| p.state == MapState::Pending)
    }

    fn release(&mut self) {
        for plane in &mut self.planes {
            // Only a mapped buffer is unmapped: unmapping an idle buffer is a
            // wgpu validation error (default handler panics).
            if plane.state == MapState::Mapped {
                plane.buffer.unmap();
                plane.state = MapState::Failed;
            }
        }
    }
}

/// The overlay sub-pass, its content-keyed image-texture cache, and the
/// **persistent** `Rgba8Unorm` image texture-array the cache maps cues into —
/// all owned by the compositor so a static caption is uploaded **once** (into a
/// layer that survives across `composite_with_overlays` calls) and reused
/// thereafter (ADR-0016 upload-once; the cache `needs_upload` flag drives the
/// `write_texture`). The texture-array is allocated once at construction
/// ([`OVERLAY_IMAGE_LAYERS`] layers of [`OVERLAY_IMAGE_MAX_DIM`] px) — never
/// per frame (ADR-E005 bounded memory).
#[cfg(feature = "overlay")]
#[derive(Debug)]
struct OverlayResources {
    subpass: crate::overlay::gpu_subpass::OverlaySubpass,
    image_cache: crate::overlay::gpu_image::ImageTextureCache,
    images: wgpu::Texture,
}

/// Extent of the pooled R8 alpha texture-array one composite needs (ADR-0058).
///
/// Only tiles that carry an alpha plane consume a layer, so an all-opaque frame
/// needs nothing beyond the 1x1x1 placeholder the bind group requires (and
/// uploads no alpha bytes). The layer count is rounded up to a power of two
/// (capped at [`MAX_TILES`]) so a scene that gains alpha tiles one at a time
/// grows the grow-only array O(log n) times, not once per added tile.
#[must_use]
pub(crate) fn alpha_array_need(tiles: &[Tile<'_>]) -> Dim3 {
    let mut count = 0_u32;
    let mut width = 1_u32;
    let mut height = 1_u32;
    for tile in tiles {
        if tile.image.alpha_plane().is_some() {
            count = count.saturating_add(1);
            width = width.max(tile.image.width());
            height = height.max(tile.image.height());
        }
    }
    Dim3 {
        width,
        height,
        layers: count.max(1).next_power_of_two().min(MAX_TILES),
    }
}

impl GpuCompositor {
    /// Build a GPU compositor, acquiring a headless device and compiling both
    /// pipelines.
    ///
    /// `target` is the load-aware admission decision (ADR-0035 Tier-1): `Some(t)`
    /// pins the compositor to the specific adapter the placement engine chose;
    /// `None` keeps the legacy `HighPerformance` adapter pick. See
    /// [`GpuContext::new`].
    ///
    /// # Errors
    ///
    /// - [`Error::NoAdapter`] / [`Error::DeviceRequest`] when no GPU is
    ///   available (the graceful-degradation path — callers fall back / skip), or
    ///   when `target` names a device no enumerated adapter matches.
    /// - [`Error::ShaderParse`] / [`Error::ShaderValidation`] if a shader is
    ///   malformed (caught by the GPU-free validator too).
    pub fn new(target: Option<&crate::backend::GpuTarget>) -> Result<Self> {
        let ctx = GpuContext::new(target)?;
        Self::with_context(ctx)
    }

    /// Build a GPU compositor on an already-acquired [`GpuContext`].
    ///
    /// # Errors
    ///
    /// Propagates shader/pipeline creation failures.
    pub fn with_context(ctx: GpuContext) -> Result<Self> {
        let device = ctx.device();

        let composite_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("multiview composite"),
            source: wgpu::ShaderSource::Wgsl(composite_wgsl().into()),
        });
        let encode_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("multiview encode"),
            source: wgpu::ShaderSource::Wgsl(encode_wgsl().into()),
        });

        let composite_layout = composite_bind_group_layout(device);
        let encode_layout = encode_bind_group_layout(device);

        let composite_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("multiview composite layout"),
                bind_group_layouts: &[Some(&composite_layout)],
                immediate_size: 0,
            });
        let encode_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("multiview encode layout"),
                bind_group_layouts: &[Some(&encode_layout)],
                immediate_size: 0,
            });

        let composite_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("multiview composite pipeline"),
            layout: Some(&composite_pipeline_layout),
            module: &composite_module,
            entry_point: Some("composite_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        let encode_pipeline_y = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("multiview encode Y pipeline"),
            layout: Some(&encode_pipeline_layout),
            module: &encode_module,
            entry_point: Some("encode_y_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        let encode_pipeline_uv = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("multiview encode UV pipeline"),
            layout: Some(&encode_pipeline_layout),
            module: &encode_module,
            entry_point: Some("encode_uv_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        #[cfg(feature = "overlay")]
        let overlay = {
            let subpass = crate::overlay::gpu_subpass::OverlaySubpass::new(&ctx)?;
            let image_cache =
                crate::overlay::gpu_image::ImageTextureCache::new(OVERLAY_IMAGE_LAYERS);
            // Allocate the persistent image texture-array ONCE: a static caption
            // uploaded the first tick survives in its layer across frames.
            let images = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("multiview overlay image layers"),
                size: wgpu::Extent3d {
                    width: OVERLAY_IMAGE_MAX_DIM,
                    height: OVERLAY_IMAGE_MAX_DIM,
                    depth_or_array_layers: OVERLAY_IMAGE_LAYERS.max(1),
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                texture_binding_view_dimension: Some(wgpu::TextureViewDimension::D2Array),
                view_formats: &[],
            });
            std::sync::Mutex::new(OverlayResources {
                subpass,
                image_cache,
                images,
            })
        };

        Ok(Self {
            ctx,
            composite_pipeline,
            composite_layout,
            encode_pipeline_y,
            encode_pipeline_uv,
            encode_layout,
            pool: std::sync::Mutex::new(SurfacePool::default()),
            #[cfg(feature = "overlay")]
            overlay,
            readback: ReadbackGate::default(),
        })
    }

    /// Bound the per-frame readback wait by the output frame `period`:
    /// `min(10 ms, period / 2)` ([`crate::readback::readback_deadline`]).
    pub fn set_frame_period(&self, period: Duration) {
        self.readback.set_frame_period(period);
    }

    /// **Test seam**: destroy the wgpu device, which loses it exactly as a
    /// driver reset would (wgpu fires the device-lost callback once the queue
    /// drains). Production never calls this.
    #[doc(hidden)]
    pub fn destroy_device_for_test(&self) {
        self.ctx.device().destroy();
    }

    /// Whether the device-lost / uncaptured-error callbacks reported the
    /// device as lost (issue #415).
    #[must_use]
    pub fn is_device_lost(&self) -> bool {
        self.ctx.health().is_lost()
    }

    /// Refuse GPU work on a lost / faulted device (issue #415): returns
    /// [`Error::GpuLost`] once the device-lost or uncaptured-error callback
    /// fired, so no call reaches a device that wgpu would panic on.
    fn admit_device(&self) -> Result<()> {
        if self.ctx.health().is_lost() {
            return Err(Error::GpuLost(
                self.ctx
                    .health()
                    .reason()
                    .unwrap_or_else(|| "device lost".to_owned()),
            ));
        }
        Ok(())
    }

    /// The current per-frame readback deadline.
    #[must_use]
    pub fn readback_deadline(&self) -> Duration {
        self.readback.deadline()
    }

    /// Frames that returned [`Error::GpuDeadline`]: a readback that missed its
    /// deadline, or a frame that failed fast while it was still outstanding.
    #[must_use]
    pub fn readback_deadline_misses(&self) -> u64 {
        self.readback.misses()
    }

    /// Frames re-composited on the CPU after a genuine GPU failure.
    #[must_use]
    pub fn cpu_fallback_frames(&self) -> u64 {
        self.ctx.health().cpu_fallback_frames()
    }

    /// The number of GPU buffer/texture allocations the surface pool has made
    /// since construction.
    ///
    /// Used by the EFF-0 allocation-count gate: once the pool is warm (first
    /// frame at a given geometry), steady-state composite ticks must NOT
    /// increase this — the pool reuses its surfaces rather than reallocating per
    /// frame. A genuine resize (a rare dimension change) is the only thing that
    /// bumps it thereafter. Returns `0` if the pool lock is momentarily
    /// poisoned (never on the hot path).
    #[must_use]
    pub fn gpu_allocation_count(&self) -> u64 {
        self.pool.lock().map_or(0, |p| p.alloc_count())
    }

    /// Cumulative source-plane payload passed to `Queue::write_texture`.
    /// Includes fill Y/UV, straight alpha and key luma. Excludes uniforms,
    /// overlay images, readback, and backend staging or driver padding.
    #[must_use]
    pub fn gpu_upload_bytes(&self) -> u64 {
        self.pool.lock().map_or(0, |pool| pool.tile_upload_bytes)
    }

    /// Composite a back-to-front stack of [`Tile`]s onto a `canvas_w x
    /// canvas_h` NV12 output, running the full fixed-order pipeline on the GPU.
    ///
    /// Semantics match [`crate::pipeline::composite`] (the CPU oracle): tiles
    /// are scaled into their destination rect (scale-at-composite; 1:1 when the
    /// `dst` size equals the source size) in slice order, clipped to the canvas;
    /// uncovered pixels take `background` (a linear canvas-gamut color). The output
    /// carries the canvas [`CanvasColor::output_tag`].
    ///
    /// # Errors
    ///
    /// - [`Error::Geometry`] for non-even / zero canvas or tile dimensions.
    /// - [`Error::GpuLimit`] when `tiles.len()` exceeds [`MAX_TILES`].
    /// - The color `Unsupported*` / `UnresolvedColor` errors when an axis has no
    ///   shader implementation or is unresolved.
    /// - [`Error::GpuRuntime`] on a buffer-map / submission failure, or when an
    ///   earlier readback has been stalled for [`crate::readback::STALL_HOLD`].
    /// - [`Error::GpuDeadline`] when the readback missed its deadline, or an
    ///   earlier missed readback is still outstanding (returned at once).
    pub fn composite(
        &self,
        canvas_w: u32,
        canvas_h: u32,
        canvas: CanvasColor,
        background: LinearRgba,
        tiles: &[Tile<'_>],
    ) -> Result<Nv12Image> {
        // The no-overlay path: composite straight into the canvas the encode
        // pass reads, with no overlay sub-pass between (byte-for-byte the prior
        // behaviour). The overlay dispatch is `composite_with_overlays`.
        //
        // Lock the surface pool for the synchronous duration of this composite:
        // its run-stable textures/buffers are reused in place (and grown only on
        // a resize). The lock is never held across an `.await` — these methods
        // are synchronous — so it cannot back-pressure the engine (invariant
        // #10).
        //
        // A stalled earlier readback is checked first (under the lock, below),
        // without waiting: while its buffers are mid-map no GPU work is
        // recorded (issue #395).
        let mut pool = self
            .pool
            .lock()
            .map_err(|_| Error::GpuRuntime("surface pool lock poisoned".to_owned()))?;
        // Admission is checked UNDER the pool lock, so a concurrent composite
        // can never pass admission and then reuse buffers another call left
        // mid-map (#395 review MC-1).
        self.admit_device()?;
        self.readback.admit()?;
        let device = self.ctx.device();
        let mut encoder =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        // Run the composite pass into the pooled linear canvas, then encode +
        // read back. The composite output texture is read in the same `pool`
        // borrow, so derive its view before the encode borrows the pool again.
        self.record_composite(
            &mut pool,
            &mut encoder,
            canvas_w,
            canvas_h,
            canvas,
            background,
            tiles,
        )?;
        let canvas_view = pool
            .canvas_lin
            .as_ref()
            .ok_or_else(|| Error::GpuRuntime("composite canvas missing".to_owned()))?
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.encode_and_read(
            &mut pool,
            &mut encoder,
            &canvas_view,
            canvas_w,
            canvas_h,
            canvas,
        )
    }

    /// Composite the `tiles`, blend an overlay `list` over the linear canvas via
    /// the overlay sub-pass, then encode to NV12 — the full
    /// composite → **overlay** → encode sequence (ADR-0016 §4.1, invariants
    /// #5 + #8).
    ///
    /// Image cues ([`crate::overlay::subpass::OverlayPrimitive::Image`]) are
    /// resolved against the compositor's content-keyed image-texture cache and
    /// uploaded **once** (a static caption uploaded the first tick it appears,
    /// reused thereafter), then sampled by the shader's `KIND_IMAGE` branch and
    /// blended premultiplied-over the linear canvas — matching the CPU reference
    /// [`crate::overlay::subpass::blend_overlays`] within SSIM/PSNR (never
    /// bit-exact). Analytic primitives (rect / line / stroke / ring) are blended
    /// in the same pass; glyphs are skipped here (they sample the persistent
    /// atlas the CLI bake owns — out of scope for this image-path dispatch).
    ///
    /// When `list` has no blendable primitive the overlay pass is skipped
    /// entirely and the result is byte-for-byte [`Self::composite`].
    ///
    /// # Errors
    ///
    /// Same as [`Self::composite`], plus [`Error::GpuRuntime`] if the overlay
    /// resources lock is poisoned.
    #[cfg(feature = "overlay")]
    pub fn composite_with_overlays(
        &self,
        canvas_w: u32,
        canvas_h: u32,
        canvas: CanvasColor,
        background: LinearRgba,
        tiles: &[Tile<'_>],
        list: &crate::overlay::subpass::OverlayDrawList,
    ) -> Result<Nv12Image> {
        // Lock the surface pool for the synchronous duration of this composite
        // (consistent lock order: pool BEFORE overlay), then run the front half
        // into the pooled linear canvas. The lock is never held across an
        // `.await` (these methods are synchronous), so it cannot back-pressure
        // the engine (invariant #10). A stalled earlier readback is checked
        // first, under the lock, without waiting (issue #395).
        let mut pool = self
            .pool
            .lock()
            .map_err(|_| Error::GpuRuntime("surface pool lock poisoned".to_owned()))?;
        // Admission is checked UNDER the pool lock, so a concurrent composite
        // can never pass admission and then reuse buffers another call left
        // mid-map (#395 review MC-1).
        self.admit_device()?;
        self.readback.admit()?;
        let device = self.ctx.device();
        let mut encoder =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });

        // Front half: composite the tiles into the pooled straight-alpha canvas.
        self.record_composite(
            &mut pool,
            &mut encoder,
            canvas_w,
            canvas_h,
            canvas,
            background,
            tiles,
        )?;
        // The view holds an internal (Arc) handle to the pooled texture, not a
        // Rust borrow of `pool`, so `pool` can be re-borrowed below.
        let composite_view = pool
            .canvas_lin
            .as_ref()
            .ok_or_else(|| Error::GpuRuntime("composite canvas missing".to_owned()))?
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        // Plan the overlay uploads (upload-once content-keyed cache) under the
        // overlay lock; the cache state must persist across frames.
        let mut guard = self
            .overlay
            .lock()
            .map_err(|_| Error::GpuRuntime("overlay resources lock poisoned".to_owned()))?;
        let resources = &mut *guard;
        let plan = crate::overlay::gpu_image::plan_image_uploads(list, &mut resources.image_cache);

        if !plan.dispatch() {
            // No blendable overlay primitive: encode the composite canvas
            // directly (the no-overlay path — byte-for-byte `composite`).
            drop(guard);
            return self.encode_and_read(
                &mut pool,
                &mut encoder,
                &composite_view,
                canvas_w,
                canvas_h,
                canvas,
            );
        }

        // Middle: record the overlay sub-pass, blending `plan` over the canvas
        // into the pooled overlaid canvas the encode pass then reads. Cues that
        // still `needs_upload` are written into the PERSISTENT image array, so a
        // static caption is uploaded once and reused.
        self.record_overlay(
            &mut pool,
            &mut encoder,
            resources,
            &composite_view,
            canvas_w,
            canvas_h,
            &plan,
        )?;
        drop(guard);
        let overlaid_view = pool
            .overlaid
            .as_ref()
            .ok_or_else(|| Error::GpuRuntime("overlaid canvas missing".to_owned()))?
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        // Back half: encode the overlaid canvas to NV12 and read it back.
        self.encode_and_read(
            &mut pool,
            &mut encoder,
            &overlaid_view,
            canvas_w,
            canvas_h,
            canvas,
        )
    }

    /// Record the overlay sub-pass into `encoder`: upload each image cue's
    /// premultiplied bytes that still `needs_upload` into its resolved layer of
    /// the **persistent** `images` texture-array (upload-once — a cue resident
    /// from a prior tick keeps its bytes), upload the packed primitive buffer,
    /// build the bind group (including binding 5, the image texture-array), and
    /// dispatch the sub-pass — blending the primitives premultiplied-over the
    /// `composite_view` linear canvas into a fresh `Rgba16Float` output the
    /// encode pass reads (a read-write `rgba16float` storage texture is not
    /// portable in WebGPU core, so input and output are distinct textures;
    /// invariants #5 + #8).
    ///
    /// # Errors
    ///
    /// [`Error::Geometry`] on a primitive-count or row-stride overflow.
    #[cfg(feature = "overlay")]
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    // reason: the overlay sub-pass is one linear resource-setup sequence (upload
    // the cues that changed -> pack the prim/uniform buffers -> build the bind
    // group with all six bindings -> record the dispatch); splitting it would
    // scatter the transient buffer/view lifetimes that must all outlive the
    // recorded pass. The args are the pool + encoder + overlay resources +
    // canvas geometry + plan; grouping them would just shift the same fields.
    // Kept as one readable function with section comments, mirroring
    // `record_composite`.
    fn record_overlay(
        &self,
        pool: &mut SurfacePool,
        encoder: &mut wgpu::CommandEncoder,
        resources: &OverlayResources,
        composite_view: &wgpu::TextureView,
        canvas_w: u32,
        canvas_h: u32,
        plan: &crate::overlay::gpu_image::ImageUploadPlan<'_>,
    ) -> Result<()> {
        use crate::overlay::gpu_subpass::{OverlayPrimGpu, OverlayUniforms};

        let device = self.ctx.device();
        let queue = self.ctx.queue();
        let subpass = &resources.subpass;
        let images = &resources.images;

        // Upload each cue that needs it into its resolved layer of the persistent
        // image array (upload-once: a cue already resident from a prior tick is
        // skipped, so a static caption is written exactly once and reused). A
        // cue larger than the bounded per-layer extent, or with a short/mismatched
        // buffer, is dropped rather than indexed/written past (hot-path rule:
        // hold last-good, never panic, never grow the allocation).
        for upload in plan.uploads() {
            if !upload.needs_upload {
                continue;
            }
            if upload.src_width == 0 || upload.src_height == 0 {
                continue;
            }
            if upload.src_width > OVERLAY_IMAGE_MAX_DIM || upload.src_height > OVERLAY_IMAGE_MAX_DIM
            {
                continue;
            }
            let expected = usize::try_from(upload.src_width)
                .ok()
                .and_then(|w| usize::try_from(upload.src_height).ok().map(|h| w * h))
                .and_then(|px| px.checked_mul(4));
            if expected != Some(upload.rgba.len()) {
                continue;
            }
            let bytes_per_row = upload
                .src_width
                .checked_mul(4)
                .ok_or_else(|| Error::Geometry("overlay image row overflow".to_owned()))?;
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: images,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: upload.layer,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                upload.rgba,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(upload.src_height),
                },
                wgpu::Extent3d {
                    width: upload.src_width,
                    height: upload.src_height,
                    depth_or_array_layers: 1,
                },
            );
        }

        // Pack the primitive count + the packed primitives into their buffers.
        let prim_count = u32::try_from(plan.prims().len())
            .map_err(|_| Error::Geometry("overlay primitive count overflow".to_owned()))?;
        let ov_uniform = OverlayUniforms {
            canvas: [canvas_w, canvas_h, prim_count, 0],
        };
        // The storage binding must be non-empty even with zero packed prims
        // (e.g. only-skipped glyphs); pad with one zeroed prim the shader's
        // `count == 0` loop never reads.
        let mut prims = plan.prims().to_vec();
        if prims.is_empty() {
            prims.push(OverlayPrimGpu::zeroed());
        }

        // Destructure the pool so the overlaid canvas, overlay uniform, prim
        // storage, and atlas placeholder are each borrowed disjointly from the
        // shared counter.
        let SurfacePool {
            alloc_count,
            overlaid,
            ov_uniform: ov_uniform_slot,
            prim_buf: prim_buf_slot,
            atlas: atlas_slot,
            ..
        } = pool;

        // Refill the pooled overlay uniform in place.
        let ov_uniform_buf = SurfacePool::fixed_buffer(ov_uniform_slot, alloc_count, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("multiview overlay uniforms"),
                size: pool::ov_uniform_size(),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        queue.write_buffer(ov_uniform_buf, 0, bytemuck::bytes_of(&ov_uniform));

        // Refill the pooled (MAX_OVERLAY_PRIMS-sized) prim storage buffer in
        // place; the shader reads only the `prim_count` entries written.
        let prim_buf = SurfacePool::fixed_buffer(prim_buf_slot, alloc_count, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("multiview overlay prims"),
                size: pool::prim_buf_size(),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        queue.write_buffer(prim_buf, 0, bytemuck::cast_slice(&prims));

        // The overlaid output canvas the encode pass reads (a distinct storage
        // texture — `rgba16float` read-write is not portable in WebGPU core),
        // pooled exactly like the composite canvas.
        let overlaid_view = SurfacePool::exact_texture(
            overlaid,
            alloc_count,
            Dim2 {
                width: canvas_w,
                height: canvas_h,
            },
            |d| linear_canvas_texture(device, d),
        )
        .create_view(&wgpu::TextureViewDescriptor::default());

        // A 1x1 placeholder glyph atlas (binding 2): glyphs are skipped by the
        // plan, so it is never sampled, but the bind group must be complete.
        // Allocated once and reused.
        let atlas = SurfacePool::fixed_texture(atlas_slot, alloc_count, || {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("multiview overlay atlas placeholder"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                texture_binding_view_dimension: None,
                view_formats: &[],
            })
        });

        let atlas_view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
        let images_view = images.create_view(&wgpu::TextureViewDescriptor::default());

        let overlay_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("multiview overlay bind"),
            layout: subpass.bind_group_layout(),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: ov_uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: prim_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(composite_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&overlaid_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&images_view),
                },
            ],
        });

        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("multiview overlay pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(subpass.pipeline());
            pass.set_bind_group(0, &overlay_bind, &[]);
            pass.dispatch_workgroups(div_ceil(canvas_w, 8), div_ceil(canvas_h, 8), 1);
        }

        Ok(())
    }

    /// Record the composite pass into `encoder`: upload the tiles and run the
    /// front half of the fixed pipeline into the pooled linear `Rgba16Float`
    /// canvas (straight alpha) the encode (or overlay) pass then reads. The
    /// surfaces come from `pool` — reused in place, grown only on a resize, never
    /// reallocated per tick (EFF-0).
    ///
    /// # Errors
    ///
    /// Same as [`Self::composite`] (geometry, tile-count, color errors).
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    // reason: a GPU composite pass is one linear sequence (size/reuse the pooled
    // surfaces -> upload tiles -> record the composite dispatch); splitting it
    // further would scatter the borrows of the pooled textures/buffers and
    // obscure the fixed pipeline order. The args are the pool (reused surfaces)
    // + encoder + the canvas/background/tiles request; grouping them would just
    // shift the same fields. Kept as one readable function with section comments.
    fn record_composite(
        &self,
        pool: &mut SurfacePool,
        encoder: &mut wgpu::CommandEncoder,
        canvas_w: u32,
        canvas_h: u32,
        canvas: CanvasColor,
        background: LinearRgba,
        tiles: &[Tile<'_>],
    ) -> Result<()> {
        require_even_positive(canvas_w, canvas_h, "canvas")?;
        let tile_count = u32::try_from(tiles.len())
            .map_err(|_| Error::GpuLimit(format!("tile count {} overflows u32", tiles.len())))?;
        if tile_count > MAX_TILES {
            return Err(Error::GpuLimit(format!(
                "{tile_count} tiles exceeds MAX_TILES ({MAX_TILES})"
            )));
        }
        // Keyer coverage and scene groups (ADR-0113, design note §3.3): every
        // key source takes its own `y_planes` layer after the fill layers, so
        // a frame needs `tiles + key sources` layers. Past the array's
        // MAX_TILES layers the frame is a typed limit, which `RunBackend`
        // composes on its persistent CPU reference (never drawn unkeyed).
        let key_sources = tiles
            .iter()
            .filter(|t| t.key.as_ref().is_some_and(|k| k.signal_source().is_some()))
            .count();
        let layers_needed = tiles.len().saturating_add(key_sources);
        if layers_needed > usize::try_from(MAX_TILES).unwrap_or(usize::MAX) {
            return Err(Error::GpuLimit(format!(
                "{} tiles + {key_sources} key sources exceed the {MAX_TILES}-layer tile array",
                tiles.len()
            )));
        }

        let device = self.ctx.device();
        let queue = self.ctx.queue();

        // Pack the per-tile params + compute the max tile extent BEFORE touching
        // the GPU pool, so a color/geometry error short-circuits without
        // growing it. The fill and key extents both size the Y array.
        let mut max_w = 2_u32;
        let mut max_h = 2_u32;
        for tile in tiles {
            max_w = max_w.max(tile.image.width());
            max_h = max_h.max(tile.image.height());
            if let Some(src) = tile
                .key
                .as_ref()
                .and_then(crate::key::TileKey::signal_source)
            {
                max_w = max_w.max(src.width());
                max_h = max_h.max(src.height());
            }
        }
        let max_dim = device.limits().max_texture_dimension_2d;
        if max_w > max_dim || max_h > max_dim {
            return Err(Error::GpuLimit(format!(
                "a {max_w}x{max_h} tile or key exceeds the device's {max_dim} texture limit"
            )));
        }
        // Destructure the pool once so each surface slot is borrowed disjointly
        // from the shared allocation counter (a `self.counter()` accessor would
        // alias the whole pool and clash with a `&mut slot` borrow).
        let SurfacePool {
            alloc_count,
            y_array,
            uv_array,
            a_array,
            y_uploads,
            uv_uploads,
            a_uploads,
            tile_upload_bytes,
            canvas_lin,
            comp_uniform,
            tile_buf,
            key_buf,
            matte_buf,
            tile_params,
            key_params,
            mattes,
            ..
        } = pool;
        // The param scratch is pooled (cleared and refilled, grow-only), so a
        // steady-state tick allocates no Vec here. Packing runs before any GPU
        // surface is touched, so a color/geometry error grows nothing.
        pack_params(
            tiles,
            canvas,
            canvas_w,
            canvas_h,
            tile_params,
            key_params,
            mattes,
        )?;
        // The texture array must have at least one layer even with zero tiles;
        // pad the params buffers so the storage bindings are non-empty (the
        // shader reads only the `tile_count` entries either way).
        if tile_params.is_empty() {
            tile_params.push(TileParams::zeroed());
            key_params.push(KeyParams::zeroed());
        }
        // The matte binding must be non-empty too (no keyed tile reads it).
        if mattes.is_empty() {
            mattes.push(0.0);
        }

        // --- size / reuse the pooled tile texture arrays ---------------------
        // Grow-only on the max tile extent; always MAX_TILES layers so the layer
        // count never forces a realloc. The shader samples each layer only over
        // that tile's freshly-written `src_w x src_h` region (textureLoad clamped
        // to src dims), so an oversized array is byte-identical to a tight one.
        let y_need = Dim3 {
            width: max_w,
            height: max_h,
            layers: MAX_TILES,
        };
        let uv_need = Dim3 {
            width: max_w / 2,
            height: max_h / 2,
            layers: MAX_TILES,
        };
        let y_tex = SurfacePool::grow_texture(y_array, alloc_count, y_uploads, y_need, |d| {
            tile_plane_texture(
                device,
                "multiview tile Y planes",
                d,
                wgpu::TextureFormat::R8Unorm,
            )
        });
        let y_array_view = y_tex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..wgpu::TextureViewDescriptor::default()
        });
        let uv_tex = SurfacePool::grow_texture(uv_array, alloc_count, uv_uploads, uv_need, |d| {
            tile_plane_texture(
                device,
                "multiview tile UV planes",
                d,
                wgpu::TextureFormat::Rg8Unorm,
            )
        });
        let uv_array_view = uv_tex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..wgpu::TextureViewDescriptor::default()
        });

        // Straight R8 alpha array (ADR-0058): grow-only on the max ALPHA-tile
        // extent + alpha-tile count; a 1x1x1 placeholder while every tile is
        // opaque (the bind group must be complete, the shader never samples it).
        let a_tex = SurfacePool::grow_texture(
            a_array,
            alloc_count,
            a_uploads,
            alpha_array_need(tiles),
            |d| {
                tile_plane_texture(
                    device,
                    "multiview tile alpha planes",
                    d,
                    wgpu::TextureFormat::R8Unorm,
                )
            },
        );
        // Explicit `D2Array`: the 1-layer placeholder's default view would be `D2`
        // and fail the bind-group layout (caught on a real adapter).
        let a_array_view = a_tex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..wgpu::TextureViewDescriptor::default()
        });

        // Track the actual physical layer written, not the source's logical
        // tile index. A key can overwrite a former fill Y layer (and vice versa),
        // while alpha layers can move independently as opaque tiles come/go.
        for (index, ((params, key), tile)) in tile_params
            .iter()
            .zip(key_params.iter())
            .zip(tiles)
            .enumerate()
        {
            let img = tile.image;
            let layer = u32::try_from(index)
                .map_err(|_| Error::GpuLimit("tile layer overflows u32".to_owned()))?;
            if y_uploads.needs_upload(layer, img) {
                write_tile_plane(
                    queue,
                    y_tex,
                    layer,
                    img.width(),
                    img.height(),
                    1,
                    img.y_plane(),
                    tile_upload_bytes,
                );
            }
            if uv_uploads.needs_upload(layer, img) {
                write_tile_plane(
                    queue,
                    uv_tex,
                    layer,
                    img.width() / 2,
                    img.height() / 2,
                    2,
                    img.uv_plane(),
                    tile_upload_bytes,
                );
            }
            if let (Some(layer), Some(alpha)) = (params.alpha_layer(), img.alpha_plane()) {
                if a_uploads.needs_upload(layer, img) {
                    write_tile_plane(
                        queue,
                        a_tex,
                        layer,
                        img.width(),
                        img.height(),
                        1,
                        alpha,
                        tile_upload_bytes,
                    );
                }
            }
            // The matte uses key luma only. Its physical layer is after fill.
            if let (Some(layer), Some(src)) = (
                key.key_layer(),
                tile.key
                    .as_ref()
                    .and_then(crate::key::TileKey::signal_source),
            ) {
                if y_uploads.needs_upload(layer, src) {
                    write_tile_plane(
                        queue,
                        y_tex,
                        layer,
                        src.width(),
                        src.height(),
                        1,
                        src.y_plane(),
                        tile_upload_bytes,
                    );
                }
            }
        }

        // --- size / reuse the pooled linear canvas ---------------------------
        let canvas_lin_view = SurfacePool::exact_texture(
            canvas_lin,
            alloc_count,
            Dim2 {
                width: canvas_w,
                height: canvas_h,
            },
            |d| linear_canvas_texture(device, d),
        )
        .create_view(&wgpu::TextureViewDescriptor::default());

        // --- refill the pooled uniform + tile-params buffers in place --------
        let comp_uniform_data = CompositeUniforms {
            canvas: [canvas_w, canvas_h, tile_count, 0],
            background: [background.r, background.g, background.b, background.a],
        };
        let comp_uniform_buf = SurfacePool::fixed_buffer(comp_uniform, alloc_count, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("multiview composite uniforms"),
                size: pool::comp_uniform_size(),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        queue.write_buffer(comp_uniform_buf, 0, bytemuck::bytes_of(&comp_uniform_data));
        let tile_param_buf = SurfacePool::fixed_buffer(tile_buf, alloc_count, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("multiview tile params"),
                size: pool::tile_buf_size(),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        queue.write_buffer(
            tile_param_buf,
            0,
            bytemuck::cast_slice(tile_params.as_slice()),
        );
        // The key/group block, parallel to the tile params (binding 6). All
        // zero for an unkeyed top tile, so an ordinary frame draws exactly as
        // before.
        let key_param_buf = SurfacePool::fixed_buffer(key_buf, alloc_count, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("multiview key params"),
                size: pool::key_buf_size(),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        queue.write_buffer(
            key_param_buf,
            0,
            bytemuck::cast_slice(key_params.as_slice()),
        );
        // The matte tables (binding 7): at most one per tile, so they always
        // fit the MAX_TILES-sized buffer (tile_count was bounded above).
        let matte_table_buf = SurfacePool::fixed_buffer(matte_buf, alloc_count, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("multiview matte tables"),
                size: pool::matte_buf_size(),
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        queue.write_buffer(matte_table_buf, 0, bytemuck::cast_slice(mattes.as_slice()));

        let composite_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("multiview composite bind"),
            layout: &self.composite_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: comp_uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: tile_param_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&y_array_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&uv_array_view),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&canvas_lin_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&a_array_view),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: key_param_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: matte_table_buf.as_entire_binding(),
                },
            ],
        });

        // --- record the composite dispatch -----------------------------------
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("multiview composite pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.composite_pipeline);
            pass.set_bind_group(0, &composite_bind, &[]);
            pass.dispatch_workgroups(div_ceil(canvas_w, 8), div_ceil(canvas_h, 8), 1);
        }

        Ok(())
    }

    /// Record the encode pass against `canvas_view` (the straight-alpha linear
    /// canvas the encode shader reads — the composite output, or the overlaid
    /// output of [`Self::record_overlay`]), submit the `encoder`, and read back
    /// the NV12 planes (invariant #5: stays NV12).
    ///
    /// # Errors
    ///
    /// - The color `Unsupported*` / `UnresolvedColor` errors when an axis has no
    ///   shader implementation or is unresolved.
    /// - [`Error::GpuRuntime`] on a buffer-map / submission failure.
    #[allow(clippy::too_many_lines)]
    // reason: the encode pass is one linear sequence (size/reuse the pooled NV12
    // output planes + encode uniform -> build the bind group -> record the two
    // dispatches -> stage + map the pooled readback buffers -> assemble the
    // Nv12Image); splitting it would scatter the pooled-resource borrows that
    // must outlive the recorded pass. Kept as one readable function with section
    // comments, mirroring `record_composite`.
    fn encode_and_read(
        &self,
        pool: &mut SurfacePool,
        encoder: &mut wgpu::CommandEncoder,
        canvas_view: &wgpu::TextureView,
        canvas_w: u32,
        canvas_h: u32,
        canvas: CanvasColor,
    ) -> Result<Nv12Image> {
        let device = self.ctx.device();
        let queue = self.ctx.queue();

        // Build the encode uniform first so a color error short-circuits before
        // any pool growth.
        let enc_uniform = EncodeUniforms::build(canvas_w, canvas_h, canvas)?;

        // Destructure the pool so the NV12 output planes, readback buffers, and
        // encode uniform are each borrowed disjointly from the shared counter.
        let SurfacePool {
            alloc_count,
            y_out,
            uv_out,
            y_readback,
            uv_readback,
            enc_uniform: enc_uniform_slot,
            ..
        } = pool;

        // --- size / reuse the pooled NV12 output planes ----------------------
        let y_out_tex = SurfacePool::exact_texture(
            y_out,
            alloc_count,
            Dim2 {
                width: canvas_w,
                height: canvas_h,
            },
            |d| {
                nv12_out_texture(
                    device,
                    "multiview NV12 Y out",
                    d,
                    wgpu::TextureFormat::R8Unorm,
                )
            },
        );
        let y_out_view = y_out_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let uv_out_tex = SurfacePool::exact_texture(
            uv_out,
            alloc_count,
            Dim2 {
                width: canvas_w / 2,
                height: canvas_h / 2,
            },
            |d| {
                nv12_out_texture(
                    device,
                    "multiview NV12 UV out",
                    d,
                    wgpu::TextureFormat::Rg8Unorm,
                )
            },
        );
        let uv_out_view = uv_out_tex.create_view(&wgpu::TextureViewDescriptor::default());

        // --- refill the pooled encode uniform in place -----------------------
        let enc_uniform_buf = SurfacePool::fixed_buffer(enc_uniform_slot, alloc_count, || {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("multiview encode uniforms"),
                size: pool::enc_uniform_size(),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        queue.write_buffer(enc_uniform_buf, 0, bytemuck::bytes_of(&enc_uniform));

        let encode_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("multiview encode bind"),
            layout: &self.encode_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: enc_uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(canvas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&y_out_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&uv_out_view),
                },
            ],
        });

        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("multiview encode pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.encode_pipeline_y);
            pass.set_bind_group(0, &encode_bind, &[]);
            pass.dispatch_workgroups(div_ceil(canvas_w, 8), div_ceil(canvas_h, 8), 1);
            pass.set_pipeline(&self.encode_pipeline_uv);
            pass.set_bind_group(0, &encode_bind, &[]);
            pass.dispatch_workgroups(div_ceil(canvas_w / 2, 8), div_ceil(canvas_h / 2, 8), 1);
        }

        // Stage each plane's copy into its pooled, padded readback buffer.
        let y_padded = self.stage_readback(
            y_readback,
            alloc_count,
            encoder,
            y_out_tex,
            canvas_w,
            canvas_h,
            1,
        )?;
        let uv_padded = self.stage_readback(
            uv_readback,
            alloc_count,
            encoder,
            uv_out_tex,
            canvas_w / 2,
            canvas_h / 2,
            2,
        )?;

        // The encoder is consumed by the submit; create a fresh local move so the
        // caller's `&mut` borrow ends cleanly (we own the submission here).
        let finished = std::mem::replace(
            encoder,
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None }),
        )
        .finish();
        let y_buf = pooled_buffer(y_readback.as_ref(), "Y readback")?;
        let uv_buf = pooled_buffer(uv_readback.as_ref(), "UV readback")?;
        let submission = queue.submit(Some(finished));
        let submitted = Instant::now();

        // ONE bounded wait for both planes, measured from submit (issue #395):
        // map both, then poll with the remaining budget. A miss holds the
        // readback as the stall and returns `GpuDeadline`.
        let pending = WgpuReadback {
            device: device.clone(),
            submission,
            planes: [PlaneMap::start(y_buf), PlaneMap::start(uv_buf)],
        };
        let mut ready = self.readback.wait(pending, submitted)?;
        let y_bytes = copy_plane(y_buf, y_padded, canvas_w, canvas_h, 1);
        let uv_bytes = copy_plane(uv_buf, uv_padded, canvas_w / 2, canvas_h / 2, 2);
        // Unmap both (every view was dropped inside `copy_plane`) so the pooled
        // buffers can be re-copied + re-mapped next tick, even on a copy error.
        ready.release();

        Nv12Image::new(canvas_w, canvas_h, y_bytes?, uv_bytes?, canvas.output_tag())
    }

    /// Reuse-or-resize the pooled readback `slot` for a `width x height` plane,
    /// then stage a copy of `texture` into it (rows padded to
    /// `COPY_BYTES_PER_ROW_ALIGNMENT`). Returns the padded bytes-per-row so the
    /// later map can strip the padding.
    #[allow(clippy::too_many_arguments)]
    // reason: a readback stage needs the pool slot + counter (disjoint borrows),
    // the encoder, the source texture, and the plane geometry; grouping them
    // would just shift the same fields and obscure the call site.
    fn stage_readback(
        &self,
        slot: &mut Option<CachedBuffer>,
        counter: &std::sync::atomic::AtomicU64,
        encoder: &mut wgpu::CommandEncoder,
        texture: &wgpu::Texture,
        width: u32,
        height: u32,
        bytes_per_px: u32,
    ) -> Result<u32> {
        let unpadded = width
            .checked_mul(bytes_per_px)
            .ok_or_else(|| Error::Geometry("readback row overflow".to_owned()))?;
        let padded = align_up(unpadded, wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let size = u64::from(padded)
            .checked_mul(u64::from(height))
            .ok_or_else(|| Error::Geometry("readback size overflow".to_owned()))?;
        let device = self.ctx.device();
        let buffer = SurfacePool::exact_buffer(slot, counter, size, |sz| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("multiview readback"),
                size: sz,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            })
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        Ok(padded)
    }
}

/// Copy the unpadded plane bytes out of a **mapped** pooled readback buffer.
/// Does not unmap (the caller releases both planes together).
fn copy_plane(
    buffer: &wgpu::Buffer,
    padded_bytes_per_row: u32,
    width: u32,
    height: u32,
    bytes_per_px: u32,
) -> Result<Vec<u8>> {
    let row_len = usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(usize::try_from(bytes_per_px).ok()?))
        .ok_or_else(|| Error::Geometry("plane row overflow".to_owned()))?;
    let rows =
        usize::try_from(height).map_err(|_| Error::Geometry("plane height overflow".to_owned()))?;
    let padded = usize::try_from(padded_bytes_per_row)
        .map_err(|_| Error::Geometry("padded stride overflow".to_owned()))?;

    // wgpu 30 makes `get_mapped_range` fallible (`Result<BufferView,
    // MapRangeError>`). Propagate a failed map as a typed readback error rather
    // than unwrapping — safety rule 3: no panics on the compositor readback
    // path; hold the typed error, never crash the output.
    let data = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|e| Error::GpuRuntime(format!("buffer get_mapped_range failed: {e}")))?;
    let mut out = Vec::with_capacity(row_len.saturating_mul(rows));
    for row in 0..rows {
        let start = row
            .checked_mul(padded)
            .ok_or_else(|| Error::Geometry("row offset overflow".to_owned()))?;
        let end = start
            .checked_add(row_len)
            .ok_or_else(|| Error::Geometry("row end overflow".to_owned()))?;
        let chunk = data
            .get(start..end)
            .ok_or_else(|| Error::GpuRuntime("readback short row".to_owned()))?;
        out.extend_from_slice(chunk);
    }
    drop(data);
    Ok(out)
}

impl crate::offclock::FrameComposer for GpuCompositor {
    fn compose_tiles(
        &self,
        canvas_w: u32,
        canvas_h: u32,
        canvas: CanvasColor,
        background: LinearRgba,
        tiles: &[Tile<'_>],
    ) -> Result<Nv12Image> {
        let out = self.composite(canvas_w, canvas_h, canvas, background, tiles);
        // An uncaptured error reported during this frame means its pixels
        // cannot be trusted: never hand them out (issue #415).
        if out.is_ok() {
            self.admit_device()?;
        }
        out
    }
}

impl crate::offclock::GpuComposer for GpuCompositor {
    fn set_frame_period(&self, period: Duration) {
        self.readback.set_frame_period(period);
    }

    fn gate_misses(&self) -> u64 {
        self.readback.misses()
    }

    fn health(&self) -> std::sync::Arc<crate::readback::GpuHealth> {
        std::sync::Arc::clone(self.ctx.health())
    }

    /// The WGSL key path (ADR-0113 §3.3) draws keyed and grouped tiles; a
    /// frame past the layer limit is a typed `GpuLimit` the run backend
    /// composes on its CPU fallback.
    fn draws_keys(&self) -> bool {
        true
    }
}

impl Compositor for GpuCompositor {
    fn kind(&self) -> BackendKind {
        BackendKind::Wgpu
    }
}

/// Pack the per-tile [`TileParams`] and the parallel [`KeyParams`] of
/// `tiles` into the pooled scratch (cleared first, so its capacity is reused
/// and a steady-state tick allocates nothing). Alpha layers are assigned
/// densely to the alpha tiles only, in slice order; key-source layers follow
/// the fill layers of `y_planes` (layer `tiles.len() + n` for the n-th key
/// source), so fill and key never share a layer.
///
/// # Errors
///
/// [`Error::Geometry`] for an odd/zero tile or key source or a malformed
/// alpha plane; the colour errors of [`TileParams::build`] /
/// [`KeyParams::build`].
fn pack_params(
    tiles: &[Tile<'_>],
    canvas: CanvasColor,
    canvas_w: u32,
    canvas_h: u32,
    tile_params: &mut Vec<TileParams>,
    key_params: &mut Vec<KeyParams>,
    mattes: &mut Vec<f32>,
) -> Result<()> {
    tile_params.clear();
    key_params.clear();
    mattes.clear();
    let mut next_alpha_layer = 0_u32;
    let mut next_key_layer = u32::try_from(tiles.len())
        .map_err(|_| Error::GpuLimit("tile layer overflows u32".to_owned()))?;
    for tile in tiles {
        let img = tile.image;
        require_even_positive(img.width(), img.height(), "tile")?;
        let params = TileParams::build(
            tile.dst_x,
            tile.dst_y,
            tile.dst_w,
            tile.dst_h,
            img.width(),
            img.height(),
            tile.opacity,
            img.color(),
            canvas,
        )?;
        let params = match &tile.mask {
            Some(mask) => params.with_mask(mask, canvas_w, canvas_h),
            None => params,
        };
        let params = match img.alpha_plane() {
            Some(alpha) => {
                // `AlphaPlanePool::attach` already enforces this; re-check
                // so a malformed plane is a typed error, never a wgpu panic.
                let expected = usize::try_from(img.width())
                    .ok()
                    .zip(usize::try_from(img.height()).ok())
                    .and_then(|(w, h)| w.checked_mul(h));
                if expected != Some(alpha.len()) {
                    return Err(Error::Geometry(format!(
                        "alpha plane length {} != {}x{}",
                        alpha.len(),
                        img.width(),
                        img.height()
                    )));
                }
                let layer = next_alpha_layer;
                next_alpha_layer = next_alpha_layer.saturating_add(1);
                params.with_alpha_layer(layer)
            }
            None => params,
        };
        let key_layer = match tile
            .key
            .as_ref()
            .and_then(crate::key::TileKey::signal_source)
        {
            Some(src) => {
                require_even_positive(src.width(), src.height(), "key source")?;
                let layer = next_key_layer;
                next_key_layer = next_key_layer.saturating_add(1);
                Some(layer)
            }
            None => None,
        };
        key_params.push(KeyParams::build(
            tile,
            key_layer,
            mattes,
            (canvas_w, canvas_h),
        )?);
        tile_params.push(params);
    }
    Ok(())
}

/// Upload one NV12 plane into a layer of a texture array.
#[allow(clippy::too_many_arguments)] // one explicit texture write and its payload counter
fn write_tile_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    layer: u32,
    width: u32,
    height: u32,
    bytes_per_px: u32,
    data: &[u8],
    uploaded_bytes: &mut u64,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: 0,
                y: 0,
                z: layer,
            },
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * bytes_per_px),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    *uploaded_bytes = uploaded_bytes.saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
}

/// Build a pooled tile-plane texture-array (`R8Unorm` Y or `Rg8Unorm` UV) at
/// `dim` — `TEXTURE_BINDING | COPY_DST`, [`pool::SurfacePool`]-owned.
fn tile_plane_texture(
    device: &wgpu::Device,
    label: &str,
    dim: Dim3,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: dim.width,
            height: dim.height,
            depth_or_array_layers: dim.layers.max(1),
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        texture_binding_view_dimension: Some(wgpu::TextureViewDimension::D2Array),
        view_formats: &[],
    })
}

/// Build the pooled linear `Rgba16Float` composite/overlaid canvas at `dim` —
/// `STORAGE_BINDING | TEXTURE_BINDING`.
fn linear_canvas_texture(device: &wgpu::Device, dim: Dim2) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("multiview linear canvas"),
        size: wgpu::Extent3d {
            width: dim.width,
            height: dim.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
        texture_binding_view_dimension: None,
        view_formats: &[],
    })
}

/// Build a pooled NV12 output plane (`R8Unorm` Y or `Rg8Unorm` UV) at `dim` —
/// `STORAGE_BINDING | COPY_SRC` (written by the encode shader, copied to the
/// readback buffer).
fn nv12_out_texture(
    device: &wgpu::Device,
    label: &str,
    dim: Dim2,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: dim.width,
            height: dim.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
        texture_binding_view_dimension: None,
        view_formats: &[],
    })
}

/// Borrow a pooled readback buffer the surrounding logic just ensured is
/// resident (typed error rather than panic on the impossible `None`).
fn pooled_buffer<'a>(slot: Option<&'a CachedBuffer>, what: &str) -> Result<&'a wgpu::Buffer> {
    slot.map(|c| &c.buffer)
        .ok_or_else(|| Error::GpuRuntime(format!("pooled {what} missing")))
}

/// Validate even, positive dimensions (NV12 4:2:0 requires even).
fn require_even_positive(w: u32, h: u32, what: &str) -> Result<()> {
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return Err(Error::Geometry(format!(
            "{what} dimensions must be positive and even (got {w}x{h})"
        )));
    }
    Ok(())
}

/// Ceil-divide `n` by `d` (`d > 0`), saturating (never panics / overflows for
/// the small workgroup divisors used here).
fn div_ceil(n: u32, d: u32) -> u32 {
    n.div_ceil(d.max(1))
}

/// Round `value` up to the next multiple of `align` (a power of two).
fn align_up(value: u32, align: u32) -> u32 {
    let a = align.max(1);
    value.div_ceil(a).saturating_mul(a)
}

/// `min_binding_size` for a `#[repr(C)]` uniform/storage block `T`.
///
/// `size_of::<T>()` is a small `usize` that fits a `u64` on every supported
/// target, so the `try_from` never fails; `NonZeroU64::new` then yields `None`
/// only for a zero-sized type (none of our blocks are). Using `try_from` keeps
/// the conversion within the `as_conversions` ban.
fn min_binding_size<T>() -> Option<NonZeroU64> {
    u64::try_from(core::mem::size_of::<T>())
        .ok()
        .and_then(NonZeroU64::new)
}

/// The composite-pass bind-group layout (mirrors `composite.wgsl` bindings).
fn composite_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("multiview composite bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: min_binding_size::<CompositeUniforms>(),
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: min_binding_size::<TileParams>(),
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 4,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::WriteOnly,
                    format: wgpu::TextureFormat::Rgba16Float,
                    view_dimension: wgpu::TextureViewDimension::D2,
                },
                count: None,
            },
            // Straight R8 per-pixel alpha layers for NV12+A tiles (ADR-0058).
            wgpu::BindGroupLayoutEntry {
                binding: 5,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                    multisampled: false,
                },
                count: None,
            },
            // Per-tile key / scene-group params (ADR-0113 §3.3), parallel to
            // binding 1.
            wgpu::BindGroupLayoutEntry {
                binding: 6,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: min_binding_size::<KeyParams>(),
                },
                count: None,
            },
            // Per-key matte tables (review MEDIA-1): 256 f32 per signal-keyed
            // tile, indexed by `KeyParams::table[0]` + the 8-bit Y code.
            wgpu::BindGroupLayoutEntry {
                binding: 7,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: min_binding_size::<f32>(),
                },
                count: None,
            },
        ],
    })
}

/// The encode-pass bind-group layout (mirrors `encode.wgsl` bindings).
fn encode_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("multiview encode bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: min_binding_size::<EncodeUniforms>(),
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::WriteOnly,
                    format: wgpu::TextureFormat::R8Unorm,
                    view_dimension: wgpu::TextureViewDimension::D2,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::WriteOnly,
                    format: wgpu::TextureFormat::Rg8Unorm,
                    view_dimension: wgpu::TextureViewDimension::D2,
                },
                count: None,
            },
        ],
    })
}

#[cfg(test)]
mod alpha_tests {
    use std::sync::Arc;

    use multiview_core::color::{
        ColorInfo, ColorPrimaries, ColorRange, MatrixCoefficients, TransferCharacteristic,
    };

    use super::{alpha_array_need, Dim3, MAX_TILES};
    use crate::gpu::uniforms::TileParams;
    use crate::pipeline::{AlphaPlanePool, CanvasColor, Nv12Image, Tile};

    fn color() -> ColorInfo {
        ColorInfo {
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristic::Bt709,
            matrix: MatrixCoefficients::Bt709,
            range: ColorRange::Limited,
        }
    }

    fn opaque(w: u32, h: u32) -> Nv12Image {
        Nv12Image::solid(w, h, 180, 128, 128, color()).expect("solid")
    }

    #[test]
    fn opaque_frame_needs_only_the_placeholder_layer() {
        let a = opaque(64, 32);
        let b = opaque(16, 16);
        let tiles = [Tile::placed(&a, 0, 0, 1.0), Tile::placed(&b, 0, 0, 0.5)];
        assert_eq!(
            alpha_array_need(&tiles),
            Dim3 {
                width: 1,
                height: 1,
                layers: 1
            }
        );
        assert_eq!(
            alpha_array_need(&[]),
            Dim3 {
                width: 1,
                height: 1,
                layers: 1
            }
        );
    }

    #[test]
    fn alpha_need_covers_only_alpha_tiles_and_rounds_layers() {
        let pool = Arc::new(AlphaPlanePool::default());
        let big_opaque = opaque(128, 128);
        let alpha_a = pool
            .attach(opaque(32, 16), &[128; 32 * 16])
            .expect("alpha a");
        let alpha_b = pool.attach(opaque(8, 24), &[64; 8 * 24]).expect("alpha b");
        let alpha_c = pool
            .attach(opaque(2, 2), &[0, 255, 0, 255])
            .expect("alpha c");
        let tiles = [
            Tile::placed(&big_opaque, 0, 0, 1.0),
            Tile::placed(&alpha_a, 0, 0, 1.0),
            Tile::placed(&alpha_b, 0, 0, 1.0),
            Tile::placed(&alpha_c, 0, 0, 1.0),
        ];
        // The opaque 128x128 tile does not inflate the alpha array; three alpha
        // tiles round up to four layers (grow O(log n), never per added tile).
        assert_eq!(
            alpha_array_need(&tiles),
            Dim3 {
                width: 32,
                height: 24,
                layers: 4
            }
        );
    }

    #[test]
    fn alpha_layer_count_is_capped_at_max_tiles() {
        let pool = Arc::new(AlphaPlanePool::default());
        let imgs: Vec<Nv12Image> = (0..MAX_TILES)
            .map(|_| pool.attach(opaque(2, 2), &[255; 4]).expect("alpha"))
            .collect();
        let tiles: Vec<Tile<'_>> = imgs.iter().map(|i| Tile::placed(i, 0, 0, 1.0)).collect();
        assert_eq!(alpha_array_need(&tiles).layers, MAX_TILES);
    }

    #[test]
    fn tile_params_carry_alpha_in_spare_lanes_without_touching_geometry() {
        let base = TileParams::build(4, 6, 20, 10, 8, 8, 0.75, color(), CanvasColor::default())
            .expect("params");
        assert_eq!(base.alpha_layer(), None);
        assert_eq!(base.dst_size, [20, 10, 0, 0]);
        let with = base.with_alpha_layer(3);
        assert_eq!(with.alpha_layer(), Some(3));
        assert_eq!(with.dst_size, [20, 10, 1, 3]);
        // Layer 0 is a real layer, distinct from "opaque".
        assert_eq!(base.with_alpha_layer(0).alpha_layer(), Some(0));
        assert_eq!(with.placement, base.placement);
        assert_eq!(with.opacity_transfer, base.opacity_transfer);
        assert_eq!(core::mem::size_of::<TileParams>(), 160, "no struct growth");
    }
}
