//! The bounded **last-good audio store** — the audio peer of the video tile
//! store ([`multiview_framestore::TileStore`]).
//!
//! A decode thread (one per source) publishes decoded+resampled
//! [`AudioBlock`]s into an [`AudioStore`]; the output clock *samples* the store
//! per tick, pulling exactly the number of frames it needs. Audio is therefore
//! **sampled, never pacing** — exactly like the video tiles (invariant #1) — and
//! the store **never back-pressures the engine** (invariant #10): the reader is
//! wait-free and a publish never blocks waiting on a reader.
//!
//! ## Gap-free by construction (ADR-R005 §4.1)
//! Unlike video, audio is a *continuous* stream: the engine pulls a contiguous
//! run of samples each tick, so a dropout must read **silence**, never a short
//! or absent block (a gap would click/desync). [`AudioStore::read`] therefore
//! always returns exactly the requested number of frames, silence-filling any
//! region that has not been written (past EOF / before the first block) or has
//! already been evicted from the bounded ring. This is the audio analogue of
//! `anullsrc` silence-fill, load-bearing for resilience invariant A
//! (resilience-and-av §4.1).
//!
//! ## Bounded — drop-oldest, never grows
//! The ring holds at most `capacity_frames` frames of interleaved PCM. A
//! producer that runs ahead of a slow reader drops the **oldest** samples beyond
//! capacity rather than growing — the data-plane "queues drop, never grow" rule.
//! A reader that has fallen behind the surviving window reads silence for the
//! evicted span and then catches the live tail.
//!
//! ## Lock-free
//! The sample window lives behind a [`multiview_framestore::SwapCell`] snapshot —
//! the same primitive the video tile store uses. The reader loads an immutable
//! snapshot without ever blocking; the writer builds the next snapshot and swaps
//! it in, and **never waits on a reader**, even one descheduled mid-read
//! (invariants #1/#10). A load only ever returns a window published into *this*
//! store. arc-swap was dropped here for vorner/arc-swap#210, which could hand one
//! store's reader another store's window (#134, ADR-T002 addendum). There is no
//! `unsafe` (this crate is `unsafe_code = forbid`) and no mutex on the read path.
//!
//! The read cursor is a single [`AtomicI64`]: the store is a single-producer /
//! single-consumer handoff (one decode thread, one output clock), and only the
//! consumer advances the cursor, so it is never torn.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use multiview_framestore::SwapCell;

use crate::error::{AudioError, Result};
use crate::format::{AudioBlock, AudioFormat};
use crate::window::Window;

/// The number of preallocated snapshot buffers the [`AudioStore::publish_window`]
/// **replace** path rotates through — the audio analogue of the video tile store's
/// triple-buffer (invariant #2). Three is the classic count for a single-producer /
/// single-consumer hand-off: at any instant the `SwapCell` slot holds one and the
/// reader may hold one in-flight clone, so a third is always free for the writer to
/// fill in place (reused via `Arc::get_mut`, never reallocated on the steady path —
/// rule 22 / ADR-T019 §2.2).
const WINDOW_POOL_SIZE: usize = 3;

/// A bounded, non-consuming measurement of source PCM at output sample positions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PcmMeasurement {
    /// Part or all of the requested span was never published or was evicted.
    Unknown,
    /// The entire requested span was published; its RMS and sample peak are in dBFS.
    Measured {
        /// Root-mean-square power of the fully covered PCM span.
        rms_dbfs: f64,
        /// Maximum sample magnitude across the fully covered PCM span.
        peak_dbfs: f64,
    },
}

/// A bounded, lock-free, gap-free last-good audio store for one source.
///
/// Construct with [`AudioStore::new`]; a decode thread feeds it with
/// [`publish`](AudioStore::publish) and the engine samples it with
/// [`read`](AudioStore::read).
#[derive(Debug)]
pub struct AudioStore {
    format: AudioFormat,
    /// Maximum number of frames retained in the ring (drop-oldest beyond this).
    capacity_frames: usize,
    /// The current immutable sample window. Swapped wholesale on each publish.
    window: SwapCell<Arc<Window>>,
    /// The consumer's absolute read cursor (next frame to be read). Only the
    /// single consumer advances it.
    read_frame: AtomicI64,
    /// Bumped on every publish, so a supervisor can tell a producing source from
    /// a silent one without reading samples.
    publishes: std::sync::atomic::AtomicU64,
    /// Whether the producer is a live **appender** ([`publish`](AudioStore::publish)).
    /// Only then may a read re-sync a cursor stranded behind the dropped window;
    /// a window-placing producer ([`publish_window`](AudioStore::publish_window))
    /// positions content deliberately, and its gaps must stay silent.
    live_append: std::sync::atomic::AtomicBool,
    /// Frames a **live** store buffers before playing, and again after running
    /// dry (0 = not a live-buffered store: plain cursor semantics).
    prebuffer_frames: i64,
    /// Whether a live-buffered store is (re)filling and reads as silence without
    /// consuming. Starts set, so the bus cannot run ahead of a late source.
    buffering: std::sync::atomic::AtomicBool,
    /// The writer-side triple-buffer pool for the allocation-free
    /// [`AudioStore::publish_window`] **replace** path (ADR-T019 §2.2). Guarded by
    /// a `Mutex` that is **uncontended in normal use** — only the single producer
    /// thread calls `publish_window`, and the wait-free reader never touches it (it
    /// reads `window` via `SwapCell`). The lock just makes the single-writer reuse
    /// of the pooled `Arc`s sound without `unsafe`. `None` until first use (the
    /// append-only `publish`/`publish_at` paths never allocate it).
    window_pool: Mutex<WindowPool>,
    /// A **timeline** store ([`AudioStore::timeline`]): content is placed at
    /// absolute frames of the OUTPUT timeline (frame = output time × rate), so
    /// the read cursor is owned by the bus clock and never jumps to a live edge.
    timeline: bool,
    /// A finite-file append store retains its earliest unread data when the
    /// consumer is delayed. Live append stores instead re-sync to their edge.
    finite_file: std::sync::atomic::AtomicBool,
    /// Pure synthetic line-up tone generated from the absolute read cursor.
    line_up_tone: bool,
}

/// The writer-side reusable snapshot pool for [`AudioStore::publish_window`].
///
/// Holds the snapshots **not currently live** in the store's `window`. On each
/// `publish_window` the writer takes a free snapshot (`Arc` strong-count 1),
/// overwrites its buffer in place, swaps it into `window`, and returns the
/// displaced window here — so the steady path performs **zero** heap allocation.
/// A fresh `Arc` is allocated only when no pooled snapshot is free (the
/// never-observed-in-SPSC contention fallback); the buffers grow to the window
/// size during the first few publishes (warm-up) and are stable thereafter.
#[derive(Debug)]
struct WindowPool {
    buffers: Vec<Arc<Window>>,
}

impl Default for WindowPool {
    fn default() -> Self {
        // Seed `WINDOW_POOL_SIZE − 1` empty buffers: together with the one the store
        // holds live in `window`, that is `WINDOW_POOL_SIZE` snapshots in
        // circulation — enough that a free buffer is always available even while the
        // reader holds an in-flight clone (the classic triple-buffer count).
        let mut buffers = Vec::with_capacity(WINDOW_POOL_SIZE);
        for _ in 1..WINDOW_POOL_SIZE {
            buffers.push(Arc::new(Window::empty()));
        }
        Self { buffers }
    }
}

impl WindowPool {
    /// Take a snapshot the writer can overwrite in place — one whose `Arc`
    /// strong-count is 1 (neither the store nor the reader references it). Prefers a
    /// free pooled buffer (reused, no allocation); allocates a fresh empty snapshot
    /// only if every pooled buffer is still referenced (never observed under the
    /// single-producer/single-consumer hand-off with three buffers).
    fn take_reusable(&mut self) -> Arc<Window> {
        if let Some(pos) = self.buffers.iter().position(|b| Arc::strong_count(b) == 1) {
            return self.buffers.swap_remove(pos);
        }
        Arc::new(Window::empty())
    }

    /// Return a displaced window to the pool for future reuse. Bounded: never holds
    /// more than [`WINDOW_POOL_SIZE`] buffers (a surplus — only possible after a
    /// fresh-allocation fallback — is dropped, keeping the resident set bounded).
    fn return_buffer(&mut self, snapshot: Arc<Window>) {
        if self.buffers.len() < WINDOW_POOL_SIZE && snapshot.is_flat() {
            self.buffers.push(snapshot);
        }
        // else: drop it. Either the pool is already at its bound (only transiently,
        // after a contention fallback), or the window is made of pages, which
        // cannot be refilled in place and would only be kept alive here.
    }
}

impl AudioStore {
    /// A store for a **live** source, which arrives on its own clock while the
    /// bus reads on the output clock. It buffers `prebuffer_frames` before it
    /// plays and again whenever it runs dry, and a read never moves the cursor
    /// past what was written, so audio arriving after a late connect or a stall
    /// is played rather than landing behind the cursor (silent forever).
    #[must_use]
    pub fn live(format: AudioFormat, capacity_frames: usize, prebuffer_frames: usize) -> Self {
        let mut store = Self::new(format, capacity_frames);
        store.prebuffer_frames = i64::try_from(prebuffer_frames.max(1)).unwrap_or(i64::MAX);
        store
    }

    /// Create an empty store of `format` that retains at most `capacity_frames`
    /// frames of buffered audio (drop-oldest beyond that).
    ///
    /// `capacity_frames` is clamped to at least one frame so a degenerate `0`
    /// never disables buffering entirely.
    #[must_use]
    pub fn new(format: AudioFormat, capacity_frames: usize) -> Self {
        Self {
            format,
            capacity_frames: capacity_frames.max(1),
            window: SwapCell::from_pointee(Window::empty()),
            read_frame: AtomicI64::new(0),
            publishes: std::sync::atomic::AtomicU64::new(0),
            live_append: std::sync::atomic::AtomicBool::new(false),
            prebuffer_frames: 0,
            buffering: std::sync::atomic::AtomicBool::new(true),
            window_pool: Mutex::new(WindowPool::default()),
            timeline: false,
            finite_file: std::sync::atomic::AtomicBool::new(false),
            line_up_tone: false,
        }
    }

    /// A synthetic line-up tone that follows the bus's exact sample cursor.
    /// No producer thread, buffering or output-clock wait is involved.
    #[must_use]
    pub fn line_up_tone(format: AudioFormat) -> Self {
        let mut store = Self::new(format, 1);
        store.line_up_tone = true;
        store
    }

    /// Whether this store generates the synthetic tone on each read.
    #[must_use]
    pub const fn is_line_up_tone(&self) -> bool {
        self.line_up_tone
    }

    /// A store whose frames are **output-timeline** positions (audio locked to
    /// vision): a producer places each block with
    /// [`publish_at`](AudioStore::publish_at) at `output time × rate`, and the
    /// bus keeps the read cursor on its own sample clock (see
    /// [`is_timeline`](AudioStore::is_timeline)). Unwritten frames read silence.
    #[must_use]
    pub fn timeline(format: AudioFormat, capacity_frames: usize) -> Self {
        let mut store = Self::new(format, capacity_frames);
        store.timeline = true;
        store
    }

    /// Mark an append store as finite-file audio. Reads resume at the oldest
    /// retained frame, while the off-clock pacer limits unread data to capacity.
    /// The consumer never waits.
    #[must_use]
    pub fn finite_file(format: AudioFormat, capacity_frames: usize) -> Self {
        let store = Self::new(format, capacity_frames);
        store.finite_file.store(true, Ordering::Relaxed);
        store
    }

    /// Whether this is a [`timeline`](AudioStore::timeline) store: the bus must
    /// position its cursor at the bus sample-clock position (absolute output
    /// frames), never at the live edge.
    #[must_use]
    pub const fn is_timeline(&self) -> bool {
        self.timeline
    }

    /// Whether a finite-file append producer must preserve unread PCM.
    #[must_use]
    pub fn is_finite_file(&self) -> bool {
        self.finite_file.load(Ordering::Relaxed)
    }

    fn finite_append_has_room(&self, next_frames: usize) -> bool {
        if !self.is_finite_file() {
            return true;
        }
        let head = self.window.load().head();
        let cursor = self.read_cursor();
        let capacity = i64::try_from(self.capacity_frames).unwrap_or(i64::MAX);
        head.saturating_sub(cursor)
            .saturating_add(i64::try_from(next_frames).unwrap_or(i64::MAX))
            <= capacity
    }

    /// The store's working format (the format every published block must match
    /// and every read block is returned in).
    #[must_use]
    pub const fn format(&self) -> AudioFormat {
        self.format
    }

    /// The number of frames currently buffered in the ring (never exceeds the
    /// configured capacity). Lock-free; primarily for tests/telemetry.
    #[must_use]
    pub fn buffered_frames(&self) -> usize {
        let window = self.window.load();
        usize::try_from(window.head().saturating_sub(window.base())).unwrap_or(0)
    }

    /// The PCM storage (in frames) allocated for the current window. Dropping the
    /// oldest frames happens before anything is allocated, so this stays within
    /// `capacity_frames` plus two partly used pages however far apart two writes
    /// are. For the bounded-memory regression test (inv #2/#5/#9).
    #[must_use]
    #[doc(hidden)]
    pub fn window_backing_capacity_frames(&self) -> usize {
        self.window
            .load()
            .backing_frames(self.format.channel_count())
    }

    /// How many publishes this store has taken. Wait-free.
    #[must_use]
    pub fn publish_count(&self) -> u64 {
        self.publishes.load(Ordering::Relaxed)
    }

    /// The reader's current **absolute** frame position — the next absolute
    /// frame index [`read`](AudioStore::read) will return. The cursor lives in
    /// the same absolute coordinate space as the writer's `base_frame`/head, so
    /// it can be aligned to absolute tick time across a re-point (RT-8a).
    ///
    /// Lock-free; only the single consumer advances it.
    #[must_use]
    pub fn read_cursor(&self) -> i64 {
        self.read_frame.load(Ordering::Relaxed)
    }

    /// Park the read cursor at an **absolute** frame position so the next
    /// [`read`](AudioStore::read) begins there.
    ///
    /// This is the re-point alignment primitive (RT-8a): when the program bus
    /// re-points onto a warm store, seeking the cursor to absolute tick time (or
    /// to the live edge, see [`seek_to_live_edge`](AudioStore::seek_to_live_edge))
    /// makes the switch sample-aligned at the seam instead of replaying evicted
    /// history from frame 0. Only the single consumer calls this.
    pub fn seek_to(&self, frame_pos: i64) {
        self.read_frame.store(frame_pos, Ordering::Relaxed);
    }

    /// Park the read cursor at the store's **live edge** — the writer's current
    /// write head (`base_frame + buffered_frames`).
    ///
    /// On a re-point onto a warm store that has been buffering drop-oldest (its
    /// `base_frame` far ahead of frame 0), a fresh cursor would read silence
    /// climbing from frame 0 through evicted history. Seeking to the live edge
    /// makes the next read start at fresh audio, so the breakaway is
    /// sample-aligned at the seam (RT-8a, decoupled-routing §5 "seek `read_frame`
    /// to the live edge"). Only the single consumer calls this.
    pub fn seek_to_live_edge(&self) {
        let head = self.window.load().head();
        self.read_frame.store(head, Ordering::Relaxed);
    }

    /// Append a decoded block to the ring (the decode thread's write).
    ///
    /// The block's samples are *copied* into the bounded ring, so it is taken by
    /// shared reference and the caller may keep it. Non-blocking and never grows
    /// past the configured capacity: when the ring would exceed `capacity_frames`,
    /// the **oldest** frames are dropped. The absolute write head advances by the
    /// block's frame count, so reads stay contiguous across publishes.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::FormatMismatch`] if `block`'s format differs from
    /// the store's working format.
    pub fn publish(&self, block: &AudioBlock) -> Result<()> {
        self.live_append.store(true, Ordering::Relaxed);
        if block.format() != self.format {
            return Err(AudioError::FormatMismatch {
                expected_rate: self.format.sample_rate(),
                expected_channels: self.format.channel_count(),
                actual_rate: block.format().sample_rate(),
                actual_channels: block.format().channel_count(),
            });
        }
        self.publish_samples(block.interleaved())
    }

    /// Append raw interleaved samples to the live edge — the **allocation-free
    /// hot-path** sibling of [`publish`](AudioStore::publish): the caller fills a
    /// reusable buffer (e.g. via
    /// [`LoopDeck::read_into`](multiview_audio::LoopDeck::read_into)) and publishes
    /// the slice directly, with no intermediate `AudioBlock` allocation (rule 22).
    /// `samples` must be in the store's working format (interleaved `f32`, the
    /// store's channel count); a length that is not a whole number of frames is
    /// rejected so the ring never tears mid-frame.
    ///
    /// Copies the samples and the pages they touch, not the window, on the sampled
    /// decode thread — never the output clock; the reader sees a stable snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::RaggedBlock`] if `samples.len()` is not a whole
    /// multiple of the store's channel count.
    pub fn publish_samples(&self, samples: &[f32]) -> Result<()> {
        self.live_append.store(true, Ordering::Relaxed);
        let channels = self.format.channel_count();
        if channels == 0 {
            return Ok(());
        }
        if samples.len() % channels != 0 {
            return Err(AudioError::RaggedBlock {
                samples: samples.len(),
                channels,
            });
        }
        // The writer runs on the *sampled decode thread*, never the output clock.
        let current = self.window.load();
        self.publishes.fetch_add(1, Ordering::Relaxed);
        self.window.store(Arc::new(current.placed(
            current.head(),
            samples,
            channels,
            self.capacity_frames,
        )));
        Ok(())
    }

    /// Write `block` at an **absolute frame index** `at` (the RTP-audio rebase
    /// seam's store entry point — ADR-T013 §4 / ADR-0033).
    ///
    /// Unlike the append-only [`publish`](AudioStore::publish), this places the
    /// block at a caller-chosen absolute index so a reordered packet lands at its
    /// **true** frame and the rebaser's anchor maps RTP time straight onto the
    /// store's absolute coordinate. An unwritten span between writes is
    /// **silence** (gap-free by construction — the new window covers the union of
    /// the old window and the placed block, with any hole left as zeroes), and a
    /// frame older than the surviving bounded window is dropped **before the merge
    /// buffer is allocated** — so the transient allocation is bounded by the store
    /// capacity, never the (potentially far larger) reorder span (drop-oldest,
    /// never grows — invariant #2/#5/#9). The placed block **overwrites** whatever
    /// occupied its frames (last write at an index wins). A negative `at` is
    /// clamped to frame `0`.
    ///
    /// Like [`publish`](AudioStore::publish) it copies the block and the pages it
    /// touches, not the window, and runs on the *sampled* ingest/decode thread,
    /// never the output clock — it is non-blocking and gives the wait-free reader
    /// a stable snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::FormatMismatch`] if `block`'s format differs from the
    /// store's working format.
    pub fn publish_at(&self, at: i64, block: &AudioBlock) -> Result<()> {
        if block.format() != self.format {
            return Err(AudioError::FormatMismatch {
                expected_rate: self.format.sample_rate(),
                expected_channels: self.format.channel_count(),
                actual_rate: block.format().sample_rate(),
                actual_channels: block.format().channel_count(),
            });
        }
        let channels = self.format.channel_count();
        if channels == 0 {
            return Ok(());
        }
        if block.frame_count() == 0 {
            return Ok(());
        }
        let current = self.window.load();
        self.publishes.fetch_add(1, Ordering::Relaxed);
        self.window.store(Arc::new(current.placed(
            at.max(0),
            block.interleaved(),
            channels,
            self.capacity_frames,
        )));
        Ok(())
    }

    /// **Replace** the live window with exactly `[base_frame, base_frame + n)` —
    /// the media-player audio rail's sliding-window write (ADR-T019 §2.2/§2.3).
    ///
    /// Unlike the append-only [`publish`](AudioStore::publish), this **does not
    /// merge** with the prior window: the new window *is* `samples` placed at
    /// `base_frame`, and any earlier content is dropped. That is exactly what the
    /// loop deck's fill loop needs: each block it re-derives the whole unplayed
    /// window `[cursor, H)` from the deck's *current* transport state and replaces
    /// the store window with it, so a transport transition (arm-exit / pause / stop)
    /// overwrites any stale pre-transition tail **before the bus reads it**
    /// (boundary-tight exit, true by construction). The reader's silence-fill keeps
    /// it gap-free: a `read` outside `[base_frame, base_frame + n)` reads silence,
    /// and the fill loop always covers the bus's next pull because the window starts
    /// at the live read cursor (`LOOKAHEAD ≥` one tick).
    ///
    /// **Allocation-free on the steady path** (rule 22): the snapshot comes from a
    /// triple-buffered preallocated pool ([`WINDOW_POOL_SIZE`]); a buffer whose
    /// `Arc` is no longer shared with the reader is reused in place, a fresh `Arc`
    /// is allocated only in the never-observed SPSC-contention fallback. The
    /// writer-side `Mutex` is uncontended (single producer); the wait-free reader
    /// never touches the pool. The placed window is **bounded** to `n` frames — the
    /// caller sizes it `≤ LOOKAHEAD`, never `capacity_frames`.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::RaggedBlock`] if `samples.len()` is not a whole
    /// multiple of the store's channel count (so the ring never tears mid-frame).
    pub fn publish_window(&self, base_frame: i64, samples: &[f32]) -> Result<()> {
        self.live_append.store(false, Ordering::Relaxed);
        if !samples.is_empty() {
            self.publishes.fetch_add(1, Ordering::Relaxed);
        }
        let channels = self.format.channel_count();
        if channels == 0 {
            return Ok(());
        }
        if samples.len() % channels != 0 {
            return Err(AudioError::RaggedBlock {
                samples: samples.len(),
                channels,
            });
        }
        // Take a reusable snapshot from the pool, overwrite it in place, swap it in,
        // and return the displaced window to the pool. One take + one return per
        // publish keeps a fixed set of buffers in circulation (pool + the one live
        // in `window`); with three buffers (pool seeds two) a free one is always
        // available even while the reader holds an in-flight clone — so the steady
        // path never reallocates. The lock is uncontended (single producer); recover
        // a poisoned guard so a prior panic elsewhere never wedges the audio path.
        let mut pool = self
            .window_pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut snapshot = pool.take_reusable();
        // `take_reusable` returns an `Arc` whose strong-count is 1 (a free pool
        // buffer or a fresh one), so `get_mut` succeeds and the fill is in place —
        // no reallocation (the `Vec` keeps its capacity across reuse).
        if let Some(inner) = Arc::get_mut(&mut snapshot) {
            inner.replace(base_frame, samples, channels);
        } else {
            // Defensive (never reached in SPSC — `take_reusable` guarantees count 1):
            // build a fresh snapshot rather than corrupt a shared one.
            let mut fresh = Window::empty();
            fresh.replace(base_frame, samples, channels);
            snapshot = Arc::new(fresh);
        }
        // Publish the new window; the displaced window returns to the pool for reuse
        // (the reader may still hold a clone of it — `take_reusable` only reuses a
        // buffer once its strong-count has fallen back to 1).
        let previous = self.window.swap(snapshot);
        pool.return_buffer(previous);
        Ok(())
    }

    /// The address of the current window's backing sample buffer (for tests:
    /// proving the triple-buffer pool reuses a *bounded* set of buffers across many
    /// `publish_window` calls rather than allocating per block — ADR-T019 §2.2).
    #[must_use]
    #[doc(hidden)]
    #[allow(clippy::as_conversions)] // reason: a pointer→usize identity cast for a test-only buffer-reuse probe; `ptr::addr`/`expose_provenance` are unstable, and no arithmetic is done on the value.
    pub fn window_backing_ptr(&self) -> usize {
        self.window.load().backing_ptr() as usize
    }

    /// Copy at most `max_frames` of the newest interleaved PCM and its exclusive
    /// end frame from ONE snapshot without touching the playback cursor. This
    /// is an off-clock observation of decoded samples, not a playback read:
    /// the decoder may have published ahead, and an idle decoder has a stable end.
    /// Stop at the last hole larger than `max_gap_frames`; shorter holes retain
    /// the ring's zero fill (e.g. rounding between adjacent packet timestamps).
    /// No padding before the oldest retained sample or beyond the newest one.
    #[must_use]
    pub fn latest_pcm(&self, max_frames: usize, max_gap_frames: usize) -> Option<(i64, Vec<f32>)> {
        let channels = self.format.channel_count();
        if channels == 0 || max_frames == 0 {
            return None;
        }
        let snapshot = self.window.load();
        let (&(mut start, end), earlier) = snapshot.covered().split_last()?;
        let limit = end
            .saturating_sub(i64::try_from(max_frames.min(self.capacity_frames)).ok()?)
            .max(snapshot.base());
        for &(lo, hi) in earlier.iter().rev() {
            if start <= limit || usize::try_from(start.checked_sub(hi)?).ok()? > max_gap_frames {
                break;
            }
            start = lo;
        }
        let start = start.max(limit);
        let frames = usize::try_from(end.checked_sub(start)?).ok()?;
        let mut samples = vec![0.0f32; frames.checked_mul(channels)?];
        snapshot.copy_to(start, &mut samples, channels);
        (!samples.is_empty()).then_some((end, samples))
    }

    /// Measure a bounded span of published PCM without moving the read cursor.
    /// A partly covered span is unknown, even if its zero-filled gaps look silent.
    /// Spans larger than the store's capacity are unknown rather than costly.
    #[must_use]
    pub fn measure_pcm(&self, start: i64, frames: usize) -> PcmMeasurement {
        if frames == 0 || frames > self.capacity_frames {
            return PcmMeasurement::Unknown;
        }
        let channels = self.format.channel_count();
        if channels == 0 {
            return PcmMeasurement::Unknown;
        }
        let Some(end) = i64::try_from(frames)
            .ok()
            .and_then(|n| start.checked_add(n))
        else {
            return PcmMeasurement::Unknown;
        };
        let snapshot = self.window.load();
        let mut cursor = start;
        for &(lo, hi) in snapshot.covered() {
            if lo > cursor {
                return PcmMeasurement::Unknown;
            }
            if hi > cursor {
                cursor = hi;
            }
            if cursor >= end {
                break;
            }
        }
        if cursor < end || start < snapshot.base() || end > snapshot.head() {
            return PcmMeasurement::Unknown;
        }
        // The span is fully covered, so the runs hold every sample of it.
        let mut power = 0.0_f64;
        let mut peak = 0.0_f64;
        snapshot.runs(start, end, channels, |_, run| {
            for sample in run {
                let sample = f64::from(*sample);
                power += sample.powi(2);
                peak = peak.max(sample.abs());
            }
        });
        let samples = frames.saturating_mul(channels);
        let power = power / f64::from(u32::try_from(samples).unwrap_or(u32::MAX));
        PcmMeasurement::Measured {
            rms_dbfs: if power > 0.0 {
                10.0 * power.log10()
            } else {
                f64::NEG_INFINITY
            },
            peak_dbfs: if peak > 0.0 {
                20.0 * peak.log10()
            } else {
                f64::NEG_INFINITY
            },
        }
    }

    /// Sample exactly `frames` contiguous frames starting at the read cursor,
    /// advancing the cursor by `frames` (the output clock's per-tick pull).
    ///
    /// Always returns a block of exactly `frames` frames in the store's format —
    /// **never short, never a gap**. Any portion of the requested span that has
    /// not been written yet (past EOF / before the first publish) or has already
    /// been evicted from the bounded ring is **silence-filled**. Wait-free: it
    /// loads one immutable snapshot and never blocks on the writer (invariant
    /// #10), so it can run on the output clock (invariant #1).
    #[must_use]
    pub fn read(&self, frames: usize) -> AudioBlock {
        if self.line_up_tone {
            let start = self
                .read_frame
                .fetch_add(i64::try_from(frames).unwrap_or(i64::MAX), Ordering::Relaxed);
            let mut generator = crate::tone::ToneGenerator::line_up(self.format);
            generator.seek_to_frame(u64::try_from(start).unwrap_or(0));
            return generator
                .next_block(frames)
                .unwrap_or_else(|_| AudioBlock::silence(self.format, frames));
        }
        let mut start = self.read_frame.load(Ordering::Relaxed);
        // Re-sync a cursor that has fallen entirely behind the retained window:
        // a live decode publishes faster than real time (connect burst, segment
        // catch-up) and the bounded ring drops its oldest frames, so a cursor
        // still parked before `base` would read silence forever. Jump to one
        // read-budget behind the live edge (never into the future), so the
        // source plays again at the next read instead of staying mute.
        {
            let snapshot = self.window.load();
            let head = snapshot.head();
            let want = i64::try_from(frames).unwrap_or(i64::MAX);
            // ...or that has run ahead of the write head by more than the ring
            // (a reconnect restarts the producer's absolute frames, or the
            // source stalled long enough that the cursor raced past it): the
            // cursor would otherwise sit in silence until the writer caught up
            // — never, for a restarted generation. Same re-sync to the edge.
            let ahead_by = start.saturating_sub(head);
            let capacity = i64::try_from(self.capacity_frames).unwrap_or(i64::MAX);
            let finite_file = self.finite_file.load(Ordering::Relaxed);
            let behind_retained = start.saturating_add(want) <= snapshot.base();
            let finite_started_late = finite_file && start > head;
            let stranded_live = !finite_file && ahead_by > capacity;
            if self.live_append.load(Ordering::Relaxed)
                && head > snapshot.base()
                && (behind_retained || finite_started_late || stranded_live)
            {
                start = if finite_file {
                    snapshot.base()
                } else {
                    head.saturating_sub(want).max(snapshot.base())
                };
            }
        }
        let want = i64::try_from(frames).unwrap_or(i64::MAX);
        // A live-buffered store: wait for the cushion, and never consume what has
        // not been written (see `live`). A stranded cursor re-syncs to one
        // cushion behind the head, not to the head itself.
        if self.prebuffer_frames > 0 {
            let snapshot = self.window.load();
            let head = snapshot.head();
            if start < snapshot.base() || start > head {
                start = head
                    .saturating_sub(self.prebuffer_frames)
                    .max(snapshot.base());
            }
            let available = head.saturating_sub(start);
            if self.buffering.load(Ordering::Relaxed) {
                if available < self.prebuffer_frames {
                    self.read_frame.store(start, Ordering::Relaxed);
                    return AudioBlock::silence(self.format, frames);
                }
                self.buffering.store(false, Ordering::Relaxed);
            } else if available < want {
                self.buffering.store(true, Ordering::Relaxed);
            }
            self.read_frame
                .store(start.saturating_add(want.min(available)), Ordering::Relaxed);
        } else {
            // Advance the cursor first: the read is a pure function of `start`,
            // and only this (single) consumer touches the cursor.
            self.read_frame
                .store(start.saturating_add(want), Ordering::Relaxed);
        }

        self.copy_span(start, frames)
    }

    /// Copy `frames` frames from absolute frame `start` **without moving the read
    /// cursor**, for a second reader beside the program bus ([`read`](Self::read)
    /// has one consumer). Wait-free; anything not retained reads as silence.
    #[must_use]
    pub fn peek(&self, start: i64, frames: usize) -> AudioBlock {
        if self.line_up_tone {
            let mut generator = crate::tone::ToneGenerator::line_up(self.format);
            generator.seek_to_frame(u64::try_from(start).unwrap_or(0));
            return generator
                .next_block(frames)
                .unwrap_or_else(|_| AudioBlock::silence(self.format, frames));
        }
        self.copy_span(start, frames)
    }

    /// Where a new [`peek`](Self::peek) reader should start: the program's
    /// position, moved into the retained window if the program is not reading.
    #[must_use]
    pub fn peek_position(&self) -> i64 {
        self.clamp_to_window(self.read_frame.load(Ordering::Relaxed))
    }

    /// Move `position` into the retained window. A generated tone retains
    /// everything, so it is returned unchanged.
    #[must_use]
    pub fn clamp_to_window(&self, position: i64) -> i64 {
        if self.line_up_tone {
            return position;
        }
        let snapshot = self.window.load();
        let head = snapshot.head();
        position.clamp(snapshot.base(), head.max(snapshot.base()))
    }

    /// The span `[start, start + frames)` of the live window, silence elsewhere.
    fn copy_span(&self, start: i64, frames: usize) -> AudioBlock {
        let channels = self.format.channel_count();
        // Start fully silent, then overlay whatever the live window provides.
        let mut out = vec![0.0f32; frames.saturating_mul(channels)];
        if channels > 0 {
            self.window.load().copy_to(start, &mut out, channels);
        }
        AudioBlock::from_interleaved(self.format, out)
            .unwrap_or_else(|_| AudioBlock::silence(self.format, frames))
    }
}

/// Lock, recovering a poisoned guard: a panic elsewhere must never wedge the
/// audio path.
fn lock<T>(q: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    q.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How far ahead of its PTS-due time a decoded block may be published into the
/// store (the store-side cushion; the store holds 4 s).
pub const PUBLISH_LEAD: std::time::Duration = std::time::Duration::from_secs(2);

/// How much decoded audio may wait (unpublished) between the decoder and the
/// pacer. While this is full the *decoder* waits — never the engine.
pub const MAX_QUEUED_AUDIO: std::time::Duration = std::time::Duration::from_secs(20);

/// The decode queue's hard bound in frames (20 s at 48 kHz).
pub const DECODED_QUEUE_CAP: usize = 960_000;

/// Offset a block's original timestamp by an exact integer sample count.
/// Compute every chunk from its absolute offset to avoid cumulative rounding.
fn chunk_pts(
    pts: multiview_core::time::MediaTime,
    frame_offset: usize,
    rate: u32,
) -> multiview_core::time::MediaTime {
    let offset_ns = i128::try_from(frame_offset)
        .unwrap_or(i128::MAX)
        .saturating_mul(1_000_000_000)
        / i128::from(rate.max(1));
    let offset_ns = i64::try_from(offset_ns).unwrap_or(i64::MAX);
    pts.saturating_add(multiview_core::time::MediaTime::from_nanos(offset_ns))
}

fn take_audio_chunk(
    pending: &mut PendingAudio,
    max_frames: usize,
    rate: u32,
) -> Result<(AudioBlock, multiview_core::time::MediaTime, bool)> {
    let remaining = pending
        .block
        .frame_count()
        .saturating_sub(pending.offset_frames);
    let frames = remaining.min(max_frames.max(1));
    let channels = pending.block.format().channel_count();
    let from = pending.offset_frames.saturating_mul(channels);
    let to = from.saturating_add(frames.saturating_mul(channels));
    let pts = chunk_pts(pending.pts, pending.offset_frames, rate);
    let samples = pending
        .block
        .interleaved()
        .get(from..to)
        .unwrap_or(&[])
        .to_vec();
    let chunk = AudioBlock::from_interleaved(pending.block.format(), samples)?;
    pending.offset_frames = pending.offset_frames.saturating_add(frames);
    Ok((
        chunk,
        pts,
        pending.offset_frames >= pending.block.frame_count(),
    ))
}

/// Consecutive decode errors tolerated before a connection is abandoned. A
/// single corrupt packet (an ad-splice, a truncated segment) must not drop the
/// source into a reconnect backoff.
const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 32;

struct PendingAudio {
    block: AudioBlock,
    pts: multiview_core::time::MediaTime,
    offset_frames: usize,
}

/// Run a source's audio decode loop: open the file/URL at `path`, decode and
/// resample each block to the store's canonical 48 kHz / `layout` / `f32`
/// format, and publish into `store` until end-of-stream or until `stop` is
/// raised — the audio peer of the video decode thread.
///
/// The decoder is opened on THIS thread (the libav context is not `Send`). The
/// decode/publish split is described on [`paced_publish_loop`].
///
/// An open failure logs and returns: the source rides silence (the store's
/// [`read`](AudioStore::read) silence-fills), keeping the output clock
/// independent of the input (invariant #1).
#[cfg(feature = "ffmpeg")]
pub fn audio_decode_loop(
    path: impl AsRef<std::path::Path>,
    layout: crate::format::ChannelLayout,
    store: &AudioStore,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    audio_decode_loop_with_headers(
        path,
        layout,
        store,
        stop,
        &multiview_ffmpeg::HttpHeaders::default(),
    );
}

/// [`audio_decode_loop`] for a live network source opened with operator HTTP
/// `headers` (same bounded-stall open as the anchored loop). Control/IO plane
/// thread only.
#[cfg(feature = "ffmpeg")]
pub fn audio_decode_loop_with_headers(
    path: impl AsRef<std::path::Path>,
    layout: crate::format::ChannelLayout,
    store: &AudioStore,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    headers: &multiview_ffmpeg::HttpHeaders,
) {
    // Honour an already-raised stop before doing any (potentially blocking) open.
    if stop.load(Ordering::Acquire) {
        return;
    }
    let opened = if headers.is_empty() {
        crate::decode::AudioFileDecoder::open(path.as_ref(), layout)
    } else {
        crate::decode::AudioFileDecoder::open_live_stoppable(path.as_ref(), layout, headers, stop)
    };
    let mut decoder = match opened {
        Ok(decoder) => decoder,
        // A stop aborted the open: not a fault of the source.
        Err(_) if stop.load(Ordering::Acquire) => return,
        Err(error) => {
            tracing::warn!(%error, "audio decode loop: open failed; source rides silence");
            return;
        }
    };
    paced_publish_loop(
        || {
            decoder
                .next_decoded()
                .map(|unit| unit.map(|u| (u.block, u.pts)))
        },
        store,
        stop,
        PUBLISH_LEAD,
        MAX_QUEUED_AUDIO,
    );
}

/// Why one connection of a live audio rail ended.
#[cfg(feature = "ffmpeg")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveEnd {
    /// The input opened and has no audio stream.
    NoAudioStream,
    /// A stop, a fault, or the end of the input.
    Other,
}

/// [`audio_decode_loop`] for a LIVE source with no video to lock to, opened with
/// the operator's HTTP `headers`. A stalled open or read aborts instead of
/// hanging this thread, so a stop stays prompt.
#[cfg(feature = "ffmpeg")]
pub fn audio_decode_loop_live(
    path: impl AsRef<std::path::Path>,
    layout: crate::format::ChannelLayout,
    store: &AudioStore,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    headers: &multiview_ffmpeg::HttpHeaders,
) -> LiveEnd {
    if stop.load(Ordering::Acquire) {
        return LiveEnd::Other;
    }
    let mut decoder = match crate::decode::AudioFileDecoder::open_live_stoppable(
        path.as_ref(),
        layout,
        headers,
        stop,
    ) {
        Ok(decoder) => decoder,
        // A stop aborted the open: not a fault of the source.
        Err(_) if stop.load(Ordering::Acquire) => return LiveEnd::Other,
        // The caller says so once, not on every connection.
        Err(AudioError::NoAudioStream) => return LiveEnd::NoAudioStream,
        Err(error) => {
            tracing::warn!(%error, "audio decode loop: open failed; source rides silence");
            return LiveEnd::Other;
        }
    };
    paced_publish_loop(
        || {
            decoder
                .next_decoded()
                .map(|unit| unit.map(|u| (u.block, u.pts)))
        },
        store,
        stop,
        PUBLISH_LEAD,
        MAX_QUEUED_AUDIO,
    );
    LiveEnd::Other
}

/// One 33-bit MPEG-TS PTS wrap period (2^33 ticks at 90 kHz) in ns.
const TS_WRAP_NS: i64 = 95_443_717_688_889;

/// Reduce a clock delta by whole 33-bit PTS wrap periods when it exceeds
/// half a period. Video and audio of one source can be unwrapped by the
/// demuxer onto different cycles (#602: audio 3 periods behind its video).
#[must_use]
pub fn wrap_reduce_ns(delta: i128) -> i128 {
    let w = i128::from(TS_WRAP_NS);
    if delta.abs() <= w / 2 {
        return delta;
    }
    let cycles = (delta + delta.signum() * (w / 2)) / w;
    delta - cycles * w
}

/// A source's mapping from its container clock to the OUTPUT timeline — the
/// same mapping its video is stamped with (audio locked to vision). A sample at
/// raw container time `t` (ns) belongs at output time `out0 + (t - raw_pts0)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtsAnchor {
    /// Changes on every (re-)anchor of the source's video.
    pub generation: u64,
    /// Output-timeline instant (ns since the run's tick-0 seed) of the anchor.
    pub out0_ns: i64,
    /// The anchor's raw container PTS in ns (the stream clock audio shares).
    pub raw_pts0_ns: i64,
}

impl PtsAnchor {
    /// Position of this anchor on the block's raw clock cycle. The two demuxers
    /// can disagree on the cycle even when these timestamps are adjacent.
    fn raw_order(&self, raw_pts_ns: i64) -> (i128, u64) {
        (
            wrap_reduce_ns(i128::from(self.raw_pts0_ns) - i128::from(raw_pts_ns)),
            self.generation,
        )
    }

    /// The output time (ns) of raw container time `raw_pts_ns`.
    #[must_use]
    pub fn output_ns(&self, raw_pts_ns: i64) -> i64 {
        let ns = self.output_ns_near(raw_pts_ns, i128::from(self.out0_ns));
        i64::try_from(ns).unwrap_or(if ns < 0 { i64::MIN } else { i64::MAX })
    }

    /// Resolve the wrap cycle near `reference_ns`, without changing the
    /// video anchor's raw-to-output clock phase.
    fn output_ns_near(&self, raw_pts_ns: i64, reference_ns: i128) -> i128 {
        let at = i128::from(self.out0_ns) + i128::from(raw_pts_ns) - i128::from(self.raw_pts0_ns);
        reference_ns + wrap_reduce_ns(at - reference_ns)
    }

    /// The absolute store frame (output time × `rate`, floored) of raw
    /// container time `raw_pts_ns`.
    #[must_use]
    pub fn frame_for(&self, raw_pts_ns: i64, rate: u32) -> i64 {
        output_ns_to_frame(self.output_ns(raw_pts_ns), rate)
    }
}

/// Output time (ns) → absolute frame at `rate` (floored, exact integer math).
#[must_use]
pub fn output_ns_to_frame(ns: i64, rate: u32) -> i64 {
    wide_output_ns_to_frame(i128::from(ns), rate)
}

fn wide_output_ns_to_frame(ns: i128, rate: u32) -> i64 {
    let f = (ns * i128::from(rate)).div_euclid(1_000_000_000);
    i64::try_from(f).unwrap_or(if f < 0 { i64::MIN } else { i64::MAX })
}

/// How far ahead of the bus cursor anchored audio is placed (a store holding
/// [`TIMELINE_CAPACITY`] frames keeps the placed lead plus a margin).
pub const ANCHORED_LEAD: std::time::Duration = std::time::Duration::from_secs(3);

/// Maximum age of a decoded block with no usable video anchor before dropping
/// it. All expired blocks drop in one pass; audio stays silent without a lock.
pub const ANCHOR_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// A decoded block held at the queue head, unplaceable, for this long means the
/// rail is wedged (placed stays 0, the queue fills, decoding freezes) while the
/// source still reads as ready: the connection is ended so the supervisor
/// reopens it with its bounded backoff. It counts only while a video anchor IS
/// published (waiting for the first usable video stamp never trips it), and with
/// `require_video_anchor` set [`ANCHOR_WAIT`] is no escape hatch for such a hold.
pub const HELD_STALL: std::time::Duration = std::time::Duration::from_secs(25);

/// The same once the input has ended: what is left of it is a few seconds at
/// most, and the next connection starts further back than that.
const ENDED_HOLD: std::time::Duration = std::time::Duration::from_secs(2);

/// A held head that a video anchor of its own clock maps no further ahead of
/// the bus cursor than this is only early (audio runs ahead of the picture
/// after a splice or a late video open): it is placed as the cursor reaches it,
/// so the watchdog does not count the hold. Anything beyond is a wrong clock.
pub const HELD_AHEAD_MAX: std::time::Duration = std::time::Duration::from_secs(120);

/// Frames a live timeline store retains: 30 s at 48 kHz.
///
/// Audio is placed ahead of the bus cursor by the lead plus up to a whole HLS
/// segment, because a segment is delivered at once. Segments of 9-10 s
/// (e.g. msnow at 9.176 s) put the first block of a burst ~10 s ahead, and a
/// slow origin delivers late segments in bursts. 6 s evicted that audio before
/// playout (heard as long silences); 30 s covers segments up to ~25 s, the
/// RFC 8216 practical maximum. Bounded: ~11.5 MB per source (stereo f32).
pub const TIMELINE_CAPACITY: usize = 1_440_000;

/// [`audio_decode_loop`] for a LIVE source whose audio is **locked to its
/// video**: each decoded block is placed with
/// [`publish_at`](AudioStore::publish_at) at the output-timeline frame its
/// container PTS maps to through `anchor` (the video stamper's mapping). `store`
/// should be an [`AudioStore::timeline`] store. See
/// [`anchored_publish_loop`].
#[cfg(feature = "ffmpeg")]
#[allow(clippy::too_many_arguments)] // the HLS request headers ride beside the existing anchor inputs
pub fn audio_decode_loop_anchored(
    path: impl AsRef<std::path::Path>,
    layout: crate::format::ChannelLayout,
    store: &AudioStore,
    stop: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    anchor: &(dyn Fn() -> Option<PtsAnchor> + Sync),
    log: Option<std::sync::Arc<crate::sync_log::SyncLog>>,
    source: &str,
    headers: &multiview_ffmpeg::HttpHeaders,
) -> LiveEnd {
    if stop.load(Ordering::Acquire) {
        return LiveEnd::Other;
    }
    let mut decoder = match crate::decode::AudioFileDecoder::open_live_stoppable(
        path.as_ref(),
        layout,
        headers,
        stop,
    ) {
        Ok(decoder) => decoder,
        // A stop aborted the open: not a fault of the source.
        Err(_) if stop.load(Ordering::Acquire) => return LiveEnd::Other,
        // The caller says so once, not on every connection.
        Err(AudioError::NoAudioStream) => return LiveEnd::NoAudioStream,
        Err(error) => {
            tracing::warn!(%error, "audio decode loop: open failed; source rides silence");
            return LiveEnd::Other;
        }
    };
    anchored_publish_loop(
        || {
            decoder
                .next_decoded()
                .map(|unit| unit.map(|u| (u.block, u.pts)))
        },
        store,
        stop,
        anchor,
        ANCHORED_LEAD,
        MAX_QUEUED_AUDIO,
        log,
        source,
        true,
    );
    LiveEnd::Other
}

/// A raw-PTS jump larger than this is a splice (the video `PtsNormalizer`
/// re-anchors there too). Audio either side of a splice is on different clocks,
/// so it is only ever mapped through anchors from its own side.
const SPLICE_NS: i64 = 10_000_000_000;

/// How far outside an audio clock span a video anchor's raw time may fall and
/// still belong to it (video's first frame after a splice is not sample-aligned
/// with audio).
const EPOCH_MARGIN_NS: i64 = 1_000_000_000;

/// Anchors retained. At the expected peak of about 4 generations a second this
/// is about 30 s, well over the 6 s of audio that can still be re-placed.
const MAX_ANCHORS: usize = 128;

/// Audio clock spans retained (one per splice).
const MAX_EPOCHS: usize = 16;

/// A backwards raw-PTS jump larger than this is a splice too: an ad that starts
/// the same clock again. Shorter than the shortest usual ad (10 s).
const RESTART_NS: i64 = 8_000_000_000;

/// One continuous span of an audio source's raw clock, between splices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Epoch {
    id: u64,
    min_ns: i64,
    max_ns: i64,
    /// The output time minus the raw time of the newest audio when it arrived:
    /// where the live edge is on this span's clock. It is the smallest value
    /// seen, until a stall moves the edge for good.
    edge_ns: Option<i128>,
    /// The newest audio `edge_ns` was measured with.
    edge_at_ns: i64,
}

impl Epoch {
    /// How long after its audio was at the live edge the picture of `anchor`
    /// shows, if it is on this span's clock. Whole 33-bit cycles are ignored
    /// (#602). On another clock the result is off by the difference between the
    /// two, for a repeated ad clock by the time between the ads.
    fn delay_ns(&self, anchor: &PtsAnchor) -> Option<i128> {
        let shift = wrap_reduce_ns(
            i128::from(anchor.out0_ns) - i128::from(anchor.raw_pts0_ns) - self.edge_ns?,
        );
        Some(shift)
    }

    /// Whether `raw_ns` is in this span, or just outside it.
    fn holds(&self, raw_ns: i64) -> bool {
        self.apart(raw_ns) == 0
    }

    /// How far `raw_ns` is outside this span: zero in it, or just outside.
    fn apart(&self, raw_ns: i64) -> i128 {
        let into = wrap_reduce_ns(i128::from(raw_ns) - i128::from(self.min_ns));
        let length = i128::from(self.max_ns) - i128::from(self.min_ns);
        let outside = (-into).max(into - length);
        if outside <= i128::from(EPOCH_MARGIN_NS) {
            0
        } else {
            outside
        }
    }
}

/// The audio side's record of its raw clock spans (split at splices).
#[derive(Debug, Clone, Default)]
pub struct EpochLog {
    epochs: VecDeque<Epoch>,
    next_end_ns: Option<i64>,
    /// The output time when audio last arrived.
    arrived_ns: Option<i128>,
}

use std::collections::VecDeque;

impl EpochLog {
    /// Record a decoded block covering raw `[start_ns, end_ns)`; returns its
    /// epoch id.
    pub fn push(&mut self, start_ns: i64, end_ns: i64) -> u64 {
        let splice = self.next_end_ns.is_some_and(|e| {
            let jump = start_ns.saturating_sub(e);
            !(-RESTART_NS..=SPLICE_NS).contains(&jump)
        });
        self.next_end_ns = Some(end_ns);
        match self.epochs.back_mut() {
            Some(cur) if !splice => {
                cur.min_ns = cur.min_ns.min(start_ns);
                cur.max_ns = cur.max_ns.max(end_ns);
                cur.id
            }
            _ => {
                let id = self.epochs.back().map_or(0, |e| e.id.saturating_add(1));
                self.epochs.push_back(Epoch {
                    id,
                    min_ns: start_ns,
                    max_ns: end_ns,
                    edge_ns: None,
                    edge_at_ns: start_ns,
                });
                while self.epochs.len() > MAX_EPOCHS {
                    self.epochs.pop_front();
                }
                id
            }
        }
    }

    /// The epoch a video anchor at `raw_ns` belongs to: the (latest) span holding
    /// it, with a small margin. An anchor outside every span is usually not on
    /// another clock: it can be older than this connection's first audio (video
    /// anchored long ago and has been healthy since) or newer than the audio
    /// decoded so far (audio reads behind video). So it belongs to the span it is
    /// nearest to, the latest on a tie. Audio that moves to a clock far away
    /// leaves the anchor with the span it already had (#734).
    fn epoch_of(&self, raw_ns: i64) -> Option<u64> {
        let outside = |e: &Epoch| {
            let before = e.min_ns.saturating_sub(raw_ns);
            let after = raw_ns.saturating_sub(e.max_ns);
            before.max(after).max(0)
        };
        // The picture can be unwrapped onto another 33-bit cycle than the audio
        // (#602), so nearness ignores whole cycles.
        let apart = |e: &Epoch| {
            let to =
                |edge: i64| wrap_reduce_ns(i128::from(raw_ns) - i128::from(edge)).unsigned_abs();
            to(e.min_ns).min(to(e.max_ns))
        };
        let inside = self
            .epochs
            .iter()
            .rev()
            .find(|e| outside(e) <= EPOCH_MARGIN_NS);
        inside
            .or_else(|| self.epochs.iter().rev().min_by_key(|e| apart(e)))
            .map(|e| e.id)
    }

    /// Note that all audio so far has arrived by output time `cursor_ns`.
    fn arrived(&mut self, cursor_ns: i128) {
        for e in &mut self.epochs {
            if e.max_ns <= e.edge_at_ns {
                continue;
            }
            self.arrived_ns = Some(cursor_ns);
            e.edge_at_ns = e.max_ns;
            let edge = cursor_ns - i128::from(e.max_ns);
            let kept = e
                .edge_ns
                .filter(|old| edge - old <= i128::from(STEADY_NS))
                .map_or(edge, |old| old.min(edge));
            e.edge_ns = Some(kept);
        }
    }

    /// Which span the picture of `anchor` goes with, and its delay.
    ///
    /// The raw time alone does not say: every ad of a break can start its clock
    /// at the same value (#734). But the audio and video readers both follow
    /// the live edge, so a picture shows about as long after its audio arrived
    /// as the picture before it did, `usual_ns`. With the audio of another ad
    /// that delay is off by the time between the ads. Lost audio, a reconnect
    /// or a frozen picture change it by a few seconds only.
    ///
    /// `None` when no span fits: its audio has not arrived.
    fn owner(&self, anchor: &PtsAnchor, usual_ns: Option<i128>) -> Option<Owner> {
        let raw = anchor.raw_pts0_ns;
        let fits = self.epochs.iter().filter_map(|e| {
            let delay_ns = e.delay_ns(anchor)?;
            let possible = -i128::from(EARLY_NS)..=i128::from(MAX_DELAY_NS);
            possible.contains(&delay_ns).then_some((
                e.apart(raw),
                Owner {
                    epoch: e.id,
                    delay_ns,
                },
            ))
        });
        let picked = if let Some(usual) = usual_ns {
            let off = |o: &Owner| (o.delay_ns - usual).unsigned_abs();
            // The programme's clock runs on through a break, so the spans on
            // either side of it fit alike: the one with this raw time is meant,
            // or the one next to it when the audio there is missing.
            fits.filter(|(_, o)| off(o) <= u128::from(STEADY_NS.unsigned_abs()))
                .min_by_key(|(apart, o)| (*apart, off(o)))
        } else {
            fits.min_by_key(|(apart, o)| (!o.typical(), *apart, o.delay_ns))
        };
        picked.map(|(_, owner)| owner)
    }

    /// The span whose picture `anchor` is when it came back nearer the live edge
    /// than the pictures before it, as after a reconnect: one that holds its raw
    /// time, at a delay a live picture has, but a shorter one than `usual_ns`.
    /// The latest such span, because a new connection starts near the edge.
    ///
    /// A longer delay is not taken. With the audio of this ad still to come, the
    /// ad before it looks like that.
    fn nearer(&self, anchor: &PtsAnchor, usual_ns: Option<i128>) -> Option<Owner> {
        let usual = usual_ns?;
        self.epochs
            .iter()
            .filter(|e| e.holds(anchor.raw_pts0_ns))
            .filter_map(|e| {
                Some(Owner {
                    epoch: e.id,
                    delay_ns: e.delay_ns(anchor)?,
                })
            })
            .filter(|owner| owner.typical() && owner.delay_ns < usual)
            .min_by_key(|owner| owner.delay_ns)
    }

    /// The newest span, when `anchor` is a picture of it that shows later than the
    /// ones before it, as when a reconnect took long. With the audio of this ad
    /// still to come, the ad before it looks the same. So the span must not have
    /// had a picture yet (`shown` are those that have), and audio must still be
    /// arriving.
    fn later(
        &self,
        anchor: &PtsAnchor,
        usual_ns: Option<i128>,
        now_ns: i128,
        shown: &[u64],
    ) -> Option<Owner> {
        let usual = usual_ns?;
        if now_ns - self.arrived_ns? > i128::from(ARRIVING_NS) {
            return None;
        }
        let e = self.epochs.back().filter(|e| !shown.contains(&e.id))?;
        let owner = Owner {
            epoch: e.id,
            delay_ns: e.delay_ns(anchor)?,
        };
        let believable = usual..=i128::from(MAX_DELAY_NS);
        (e.holds(anchor.raw_pts0_ns) && owner.typical() && believable.contains(&owner.delay_ns))
            .then_some(owner)
    }

    /// The span [`epoch_of`](Self::epoch_of) gives this anchor, unless the
    /// anchor is on another clock altogether.
    fn by_raw_time(&self, anchor: &PtsAnchor) -> Option<Owner> {
        let id = self.epoch_of(anchor.raw_pts0_ns)?;
        let e = self.epochs.iter().find(|e| e.id == id)?;
        let delay_ns = e.delay_ns(anchor)?;
        // Further off than this it is another clock, not a slow connection.
        (delay_ns.unsigned_abs() <= SAME_CLOCK_NS.unsigned_abs().into()).then_some(Owner {
            epoch: id,
            delay_ns,
        })
    }
}

/// The largest delay either way that still counts as the same clock.
const SAME_CLOCK_NS: i64 = 120_000_000_000;

/// A picture cannot show before it reached the live edge, except for how much
/// later the audio reader got there, as after an audio reconnect.
const EARLY_NS: i64 = 3_000_000_000;

/// The least a live picture is delayed: the jitter hold every one gets.
const LEAST_DELAY_NS: i64 = 2_000_000_000;

/// The longest believable delay of a live picture.
const MAX_DELAY_NS: i64 = 45_000_000_000;

/// How far the delay of one picture may be from the one before it.
const STEADY_NS: i64 = 9_000_000_000;

/// Audio that has not arrived for this long has stopped: longer than the usual
/// segment of a live playlist.
const ARRIVING_NS: i64 = 8_000_000_000;

/// How long after its picture showed an anchor may still move to audio that
/// arrived later.
const SETTLE_NS: i64 = 10_000_000_000;

/// The audio clock span a picture anchor goes with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owner {
    epoch: u64,
    delay_ns: i128,
}

impl Owner {
    /// Whether the delay is one a live picture has. A shorter one was measured
    /// on audio that arrived late, as after an audio reconnect, and says
    /// nothing about the next picture.
    fn typical(&self) -> bool {
        self.delay_ns >= i128::from(LEAST_DELAY_NS)
    }
}

/// Where a picture anchor stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placing {
    /// Not looked at, or out of order: goes by raw time alone.
    New,
    /// Its audio has not been decoded yet: it maps nothing.
    Waiting,
    Of(Owner),
}

/// The set of video anchors a source has published, and how audio maps through
/// them.
///
/// Every publish is rebased on the frame it was taken at, so generation `g`
/// governs raw times `t >= g.raw_pts0_ns` until a later one takes over. A block
/// at raw `t` therefore maps through the anchor of its own clock span with the
/// greatest `raw_pts0_ns <= t`, which is where video put a frame at raw `t`. A
/// block from before the first anchor of its span uses that first anchor (the
/// same linear mapping, extended back).
#[derive(Debug)]
pub struct AnchorMap {
    rate: u32,
    /// Mappings further than this from the bus cursor are treated as wrong.
    far_frames: i64,
    anchors: VecDeque<(PtsAnchor, Placing)>,
    /// Legacy self-anchors are never installed by live ingestion: audio must
    /// stay silent until a video anchor maps its clock span.
    unlocked: Vec<(u64, PtsAnchor)>,
}

impl AnchorMap {
    /// An empty map at `rate`.
    #[must_use]
    pub const fn new(rate: u32, far_frames: i64) -> Self {
        Self {
            rate,
            far_frames,
            anchors: VecDeque::new(),
            unlocked: Vec::new(),
        }
    }

    /// Record the source's latest anchor; true if it is a new generation.
    pub fn observe(&mut self, latest: Option<PtsAnchor>) -> bool {
        let Some(a) = latest else { return false };
        if self
            .anchors
            .back()
            .is_some_and(|(b, _)| b.generation == a.generation)
        {
            return false;
        }
        self.anchors.push_back((a, Placing::New));
        while self.anchors.len() > MAX_ANCHORS {
            self.anchors.pop_front();
        }
        true
    }

    /// Decide which audio clock span each anchor goes with. An anchor keeps its
    /// span once its picture has been on for a while, also after the span is
    /// forgotten, so an old picture never maps the audio of a later ad.
    pub fn settle(&mut self, epochs: &mut EpochLog, cursor: i64) {
        let cursor_ns =
            (i128::from(cursor) * 1_000_000_000).div_euclid(i128::from(self.rate.max(1)));
        epochs.arrived(cursor_ns);
        if epochs.epochs.is_empty() {
            return;
        }
        let mut usual = None;
        let mut before: Option<(PtsAnchor, Option<u64>)> = None;
        // The spans the anchors so far go with.
        let mut shown = Vec::new();
        for (anchor, placing) in &mut self.anchors {
            // A picture well before the previous one on the output is not in
            // playing order, so there only the raw time is left to go by.
            let in_order =
                before.is_none_or(|(b, _)| anchor.out0_ns >= b.out0_ns.saturating_sub(SETTLE_NS));
            let settling = cursor_ns - i128::from(anchor.out0_ns) <= i128::from(SETTLE_NS);
            // One whose span has its raw time stays there. Another may still be
            // on its way.
            let open = match placing {
                Placing::New | Placing::Waiting => true,
                Placing::Of(owner) => {
                    settling
                        && epochs
                            .epochs
                            .iter()
                            .any(|e| e.id == owner.epoch && !e.holds(anchor.raw_pts0_ns))
                }
            };
            if in_order && open {
                // A picture further on the same clock is the same feed after a
                // stall. An ad that starts the clock again is not further on.
                let carries_on = || {
                    let (b, epoch) = before?;
                    let e = epochs.epochs.iter().find(|e| Some(e.id) == epoch)?;
                    let step =
                        wrap_reduce_ns(i128::from(anchor.raw_pts0_ns) - i128::from(b.raw_pts0_ns));
                    (step > i128::from(EPOCH_MARGIN_NS) && e.holds(anchor.raw_pts0_ns)).then_some(
                        Owner {
                            epoch: e.id,
                            delay_ns: e.delay_ns(anchor)?,
                        },
                    )
                };
                let found = epochs
                    .owner(anchor, usual)
                    .or_else(carries_on)
                    .or_else(|| epochs.nearer(anchor, usual))
                    .or_else(|| epochs.later(anchor, usual, cursor_ns, &shown))
                    .or_else(|| {
                        // Nothing fits, and it is not that the audio is still to
                        // come: go by raw time alone.
                        (!settling).then(|| epochs.by_raw_time(anchor)).flatten()
                    });
                match (found, &placing) {
                    (Some(owner), _) => *placing = Placing::Of(owner),
                    (None, Placing::New) => *placing = Placing::Waiting,
                    (None, _) => {}
                }
            }
            if let Placing::Of(owner) = placing {
                // The span's live edge gets more exact as its audio arrives.
                if settling {
                    if let Some(e) = epochs.epochs.iter().find(|e| e.id == owner.epoch) {
                        owner.delay_ns = e.delay_ns(anchor).unwrap_or(owner.delay_ns);
                    }
                }
                usual = owner.typical().then_some(owner.delay_ns);
            }
            let epoch = match placing {
                Placing::Of(owner) => Some(owner.epoch),
                Placing::New | Placing::Waiting => None,
            };
            shown.extend(epoch);
            before = Some((*anchor, epoch));
        }
    }

    /// The anchors of audio clock span `epoch`.
    fn of_epoch<'a>(
        &'a self,
        epoch: u64,
        epochs: &'a EpochLog,
    ) -> impl Iterator<Item = &'a PtsAnchor> {
        self.anchors
            .iter()
            .filter(move |(a, owner)| {
                let of = match owner {
                    Placing::New => epochs.epoch_of(a.raw_pts0_ns),
                    Placing::Waiting => None,
                    Placing::Of(owner) => Some(owner.epoch),
                };
                of == Some(epoch)
            })
            .map(|(a, _)| a)
    }

    /// Do not let a wrapped comparison revive an anchor that another anchor
    /// of the same span superseded on the output timeline more than half a
    /// cycle ago. Keep that successor (or a more recent one) as a phase reference.
    fn retired_before(&self, epoch: u64, epochs: &EpochLog, cursor_ns: i128) -> Option<i64> {
        self.of_epoch(epoch, epochs)
            .filter(|a| cursor_ns - i128::from(a.out0_ns) > i128::from(TS_WRAP_NS / 2))
            .map(|a| a.out0_ns)
            .max()
    }

    /// Fall back to playing `epoch` unlocked: raw `raw_ns` plays at `at_frame`.
    pub fn play_unlocked(&mut self, epoch: u64, raw_ns: i64, at_frame: i64) {
        let out0_ns = i128::from(at_frame) * 1_000_000_000 / i128::from(self.rate.max(1));
        self.unlocked.retain(|(e, _)| *e != epoch);
        self.unlocked.push((
            epoch,
            PtsAnchor {
                generation: 0,
                out0_ns: i64::try_from(out0_ns).unwrap_or(i64::MAX),
                raw_pts0_ns: raw_ns,
            },
        ));
        if self.unlocked.len() > MAX_EPOCHS {
            self.unlocked.remove(0);
        }
    }

    /// Where a block at raw `raw_ns` in audio clock span `epoch` goes.
    ///
    /// A video anchor of the block's own span always wins over a self-anchor,
    /// so audio locks as soon as video maps it, and follows every later
    /// generation. A video mapping BEHIND the cursor means the block is late
    /// (its picture has aired): the caller drops it, never re-seats it
    /// unlocked. Only a mapping more than `far_frames` AHEAD is taken as not
    /// belonging to this audio.
    ///
    /// With a stale anchor, a genuine jump of about one wrap can still look
    /// on time when resolved near the cursor.
    #[must_use]
    pub fn map(&self, raw_ns: i64, epoch: u64, epochs: &EpochLog, cursor: i64) -> Mapped {
        // A retained anchor can be older than half a wrap. Resolve its clock
        // phase near playout, but still select only anchors in this raw epoch.
        let cursor_ns =
            (i128::from(cursor) * 1_000_000_000).div_euclid(i128::from(self.rate.max(1)));
        let video_frame =
            |a: &PtsAnchor| wide_output_ns_to_frame(a.output_ns_near(raw_ns, cursor_ns), self.rate);
        let not_far_ahead =
            |a: &PtsAnchor| video_frame(a).saturating_sub(cursor) <= self.far_frames;
        let retired_before = self.retired_before(epoch, epochs, cursor_ns);
        let mine = || {
            self.of_epoch(epoch, epochs)
                .filter(|a| retired_before.is_none_or(|out| a.out0_ns >= out) && not_far_ahead(a))
        };
        let video = mine()
            .filter(|a| a.raw_order(raw_ns).0 <= 0)
            .max_by_key(|a| a.raw_order(raw_ns))
            .or_else(|| mine().min_by_key(|a| a.raw_order(raw_ns)));
        if let Some(a) = video {
            let at = video_frame(a);
            // A generation covers output only up to where the next one starts:
            // audio it maps past that point is media video skipped (a gap close
            // or a dropped frame) and must not overwrite what the next shows.
            let superseded = mine()
                .filter(|n| n.raw_order(raw_ns).0 > 0 && n.generation > a.generation)
                .min_by_key(|n| n.raw_order(raw_ns))
                .is_some_and(|n| {
                    let cutoff = n.output_ns_near(n.raw_pts0_ns, cursor_ns);
                    at >= wide_output_ns_to_frame(cutoff, self.rate)
                });
            return if superseded {
                Mapped::Skipped
            } else {
                Mapped::Video(at)
            };
        }
        self.unlocked
            .iter()
            .find(|(e, _)| *e == epoch)
            .map(|(_, a)| a.frame_for(raw_ns, self.rate))
            .filter(|at| at.saturating_sub(cursor).abs() <= self.far_frames)
            .map_or(Mapped::None, Mapped::Unlocked)
    }

    /// How many frames AHEAD of `cursor` a block would land through a video
    /// anchor of its own clock span, ignoring the "far ahead" rejection
    /// [`map`](Self::map) applies. `Some(d)` with `d > far_frames` means the
    /// audio is merely ahead of the picture and becomes placeable by itself as
    /// the cursor advances; `None` means no anchor of this span exists.
    #[must_use]
    fn ahead_by(&self, raw_ns: i64, epoch: u64, epochs: &EpochLog, cursor: i64) -> Option<i64> {
        let cursor_ns =
            (i128::from(cursor) * 1_000_000_000).div_euclid(i128::from(self.rate.max(1)));
        let retired_before = self.retired_before(epoch, epochs, cursor_ns);
        let mine = || {
            self.of_epoch(epoch, epochs)
                .filter(|a| retired_before.is_none_or(|out| a.out0_ns >= out))
        };
        let a = mine()
            .filter(|a| a.raw_order(raw_ns).0 <= 0)
            .max_by_key(|a| a.raw_order(raw_ns))
            .or_else(|| mine().min_by_key(|a| a.raw_order(raw_ns)))?;
        let at = wide_output_ns_to_frame(a.output_ns_near(raw_ns, cursor_ns), self.rate);
        Some(at.saturating_sub(cursor))
    }

    /// [`map`](Self::map) as a frame (either mapping), for placement.
    #[must_use]
    pub fn frame_for(
        &self,
        raw_ns: i64,
        epoch: u64,
        epochs: &EpochLog,
        cursor: i64,
    ) -> Option<i64> {
        match self.map(raw_ns, epoch, epochs, cursor) {
            Mapped::Video(at) | Mapped::Unlocked(at) => Some(at),
            Mapped::Skipped | Mapped::None => None,
        }
    }
}

/// The result of [`AnchorMap::map`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mapped {
    /// Through a video anchor: locked to the picture.
    Video(i64),
    /// Through a self-anchor (no video mapping): unlocked.
    Unlocked(i64),
    /// Media the picture skipped (a later generation already owns that
    /// output): drop it.
    Skipped,
    /// No mapping yet.
    None,
}

/// One decoded block awaiting (or retained after) placement.
#[derive(Debug, Clone)]
pub struct PendingBlock {
    block: AudioBlock,
    raw_ns: i64,
    epoch: u64,
    enqueued_at: std::time::Instant,
}

/// The decoder → placer hand-off: decoded blocks, their total frames, and the
/// audio clock spans they cover.
#[derive(Debug, Default)]
pub struct DecodedQueue {
    units: VecDeque<PendingBlock>,
    frames: usize,
    epochs: EpochLog,
    /// Frames decoded into the queue (telemetry).
    pub decoded_frames: u64,
    /// Frames dropped because the queue was full (telemetry).
    pub overflow_frames: u64,
    /// The raw time of a picture that waits for its audio (set by the placer).
    wanted_ns: Option<i64>,
}

impl DecodedQueue {
    /// Queue a decoded block at raw PTS `raw_ns`, dropping the oldest beyond
    /// `max_frames` (bounded: the network read is never stalled).
    pub fn push(&mut self, block: AudioBlock, raw_ns: i64, rate: u32, max_frames: usize) {
        let frames = block.frame_count();
        let dur = i64::try_from(frames)
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            / i64::from(rate.max(1));
        let epoch = self.epochs.push(raw_ns, raw_ns.saturating_add(dur));
        self.frames = self.frames.saturating_add(frames);
        self.decoded_frames = self
            .decoded_frames
            .saturating_add(u64::try_from(frames).unwrap_or(0));
        self.units.push_back(PendingBlock {
            block,
            raw_ns,
            epoch,
            enqueued_at: std::time::Instant::now(),
        });
        while self.frames > max_frames {
            let Some(old) = self.units.pop_front() else {
                break;
            };
            self.frames = self.frames.saturating_sub(old.block.frame_count());
            self.overflow_frames = self
                .overflow_frames
                .saturating_add(u64::try_from(old.block.frame_count()).unwrap_or(0));
        }
    }

    /// Whether nothing is queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Whether a picture waits for audio that is not queued: no queued span holds
    /// its raw time. That audio is still to come, so a full queue must not stop the
    /// decoder (#734).
    fn lacks_wanted(&self) -> bool {
        let (Some(raw_ns), Some(front)) = (self.wanted_ns, self.units.front()) else {
            return false;
        };
        !self
            .epochs
            .epochs
            .iter()
            .any(|e| e.id >= front.epoch && e.holds(raw_ns))
    }
}

/// The placer's state: the anchor map plus the placed blocks that may still be
/// unplayed (re-placed whenever a new generation arrives).
#[derive(Debug)]
pub struct Placer {
    map: AnchorMap,
    history: VecDeque<PendingBlock>,
    history_frames: usize,
    lead_frames: i64,
    wait: std::time::Duration,
    log: Option<std::sync::Arc<crate::sync_log::SyncLog>>,
    source: String,
    /// The lock state last logged (`None` before the first placement).
    locked: Option<bool>,
    /// A source with video must never self-anchor audio if video is unavailable.
    require_video_anchor: bool,
    /// Blocks dropped as late (behind the picture).
    late_dropped: u64,
    /// Per-window telemetry, summarised every [`STATS_PERIOD`].
    stats: PlacerStats,
    /// When the queue head first became (and has stayed) unplaceable for want of
    /// a usable video anchor; cleared as soon as a step does not hold.
    held_since: Option<std::time::Instant>,
    /// Distance (frames) the held head was ahead of the cursor last step.
    last_ahead: Option<i64>,
    /// The span and delay last logged by [`Self::log_match`].
    matched: Option<Owner>,
}

/// How often the placer logs its per-source summary.
const STATS_PERIOD: std::time::Duration = std::time::Duration::from_secs(5);

/// Frame counts for one telemetry window, so a source that decodes audio but
/// airs little of it shows *where* the audio went.
#[derive(Debug, Default)]
struct PlacerStats {
    since: Option<std::time::Instant>,
    placed: u64,
    late: u64,
    skipped: u64,
    held_steps: u64,
    generations: u64,
    replaces: u64,
}

impl Placer {
    /// A placer at `rate` placing up to `lead_frames` ahead of the cursor, and
    /// dropping each queued block without a usable video anchor at age `wait`.
    #[must_use]
    pub const fn new(rate: u32, lead_frames: i64, wait: std::time::Duration) -> Self {
        Self {
            map: AnchorMap::new(rate, lead_frames.saturating_mul(10)),
            history: VecDeque::new(),
            history_frames: 0,
            lead_frames,
            wait,
            log: None,
            source: String::new(),
            locked: None,
            require_video_anchor: false,
            late_dropped: 0,
            held_since: None,
            last_ahead: None,
            matched: None,
            stats: PlacerStats {
                since: None,
                placed: 0,
                late: 0,
                skipped: 0,
                held_steps: 0,
                generations: 0,
                replaces: 0,
            },
        }
    }

    /// Require a real video mapping; hold audio as silence if none exists.
    #[must_use]
    pub const fn require_video_anchor(mut self) -> Self {
        self.require_video_anchor = true;
        self
    }

    /// Name the source in this placer's log lines.
    #[must_use]
    pub fn with_source(mut self, source: &str) -> Self {
        source.clone_into(&mut self.source);
        self
    }

    /// Record every placement (and clear) into `log`, for on-air A/V offset
    /// measurement.
    #[must_use]
    pub fn with_log(mut self, log: Option<std::sync::Arc<crate::sync_log::SyncLog>>) -> Self {
        self.log = log;
        self
    }

    /// One placement pass at bus `cursor`: take every queued block due within
    /// the lead and write it at its mapped frame. On a new anchor generation
    /// the unplayed window is cleared and the retained blocks are re-placed
    /// with the new mapping (so a step of one frame period repeats or drops
    /// that much audio exactly where video held or dropped a frame, and a
    /// stretch reads silence while the picture is frozen).
    #[allow(clippy::too_many_lines)] // reason: one placement pass; splitting would scatter the shared batch/held state.
    pub fn step(
        &mut self,
        store: &AudioStore,
        queue: &mut DecodedQueue,
        latest: Option<PtsAnchor>,
        cursor: i64,
        now: std::time::Instant,
    ) {
        let changed = self.map.observe(latest);
        self.map.settle(&mut queue.epochs, cursor);
        self.log_match(cursor);
        if changed {
            self.stats.generations = self.stats.generations.saturating_add(1);
        }
        let mut batch: Vec<PendingBlock> = Vec::new();
        let mut held = false;
        // The held head maps through video but lies further ahead than the
        // placement window: it becomes placeable as the cursor advances, so the
        // hold is a legitimate wait, not a wedge (see `HELD_AHEAD_MAX`).
        let mut waiting_ahead: Option<i64> = None;
        // Scan only when the head has no mapping. Cache the newest proven
        // video-locked epoch for this pass so a long stale prefix is linear.
        let mut superseding_epoch = None;
        while let Some(front) = queue.units.front() {
            let mapped = self
                .map
                .map(front.raw_ns, front.epoch, &queue.epochs, cursor);
            if let Mapped::Video(at) | Mapped::Unlocked(at) = mapped {
                let locked = matches!(mapped, Mapped::Video(_));
                if self.locked != Some(locked) {
                    self.locked = Some(locked);
                    tracing::info!(source = %self.source, locked, raw_ns = front.raw_ns, at, cursor, "live audio: lock state changed");
                }
                let frames = i64::try_from(front.block.frame_count()).unwrap_or(0);
                if at.saturating_add(frames) <= cursor {
                    // Late: its picture has already aired. Drop it, never re-seat.
                    self.late_dropped = self.late_dropped.saturating_add(1);
                    if self.late_dropped % 100 == 1 {
                        tracing::info!(source = %self.source, behind_frames = cursor - at, dropped = self.late_dropped, "live audio: dropping late audio (behind the picture)");
                    }
                    if let Some(unit) = queue.units.pop_front() {
                        queue.frames = queue.frames.saturating_sub(unit.block.frame_count());
                        self.stats.late = self
                            .stats
                            .late
                            .saturating_add(u64::try_from(unit.block.frame_count()).unwrap_or(0));
                    }
                    continue;
                }
                if at > cursor.saturating_add(self.lead_frames) {
                    break;
                }
                let Some(unit) = queue.units.pop_front() else {
                    break;
                };
                queue.frames = queue.frames.saturating_sub(unit.block.frame_count());
                batch.push(unit);
            } else if mapped == Mapped::Skipped {
                self.discard_unmapped_head(queue);
            } else {
                // A replay can overlap an older raw-PTS span. Its video anchor
                // belongs to the newer epoch, leaving the old queue head with
                // no mapping. Discard only that unmappable head, and only after
                // a later queued epoch demonstrably maps through video. Never
                // skip a mapped old block or promote the replay to an anchor.
                let newer_video_epoch = *superseding_epoch
                    .get_or_insert_with(|| self.newer_video_epoch(queue, front.epoch, cursor));
                if newer_video_epoch.is_some_and(|epoch| front.epoch < epoch) {
                    self.discard_unmapped_head(queue);
                    continue;
                }
                if self.require_video_anchor
                    || now.saturating_duration_since(front.enqueued_at) < self.wait
                {
                    self.stats.held_steps = self.stats.held_steps.saturating_add(1);
                    held = true;
                    let max_ahead = HELD_AHEAD_MAX
                        .as_secs()
                        .saturating_mul(i64::from(self.map.rate).unsigned_abs());
                    waiting_ahead = self
                        .map
                        .ahead_by(front.raw_ns, front.epoch, &queue.epochs, cursor)
                        .filter(|d| *d > 0 && d.unsigned_abs() <= max_ahead);
                    break;
                }
                tracing::warn!(
                    source = %self.source,
                    raw_ns = front.raw_ns,
                    cursor,
                    latest = ?latest,
                    "live audio: no usable video anchor; dropping held audio, retaining silence"
                );
                if let Some(unit) = queue.units.pop_front() {
                    queue.frames = queue.frames.saturating_sub(unit.block.frame_count());
                    self.stats.skipped = self
                        .stats
                        .skipped
                        .saturating_add(u64::try_from(unit.block.frame_count()).unwrap_or(0));
                }
            }
        }
        // Only a hold DESPITE a published video anchor is a wedge; waiting for the
        // first usable video stamp (startup, video reconnect) is not.
        // A head merely ahead of the window only gets credit while the cursor
        // is demonstrably closing the distance: each step the distance shrinks
        // restarts the clock, so a frozen cursor or a re-anchor that keeps the
        // audio permanently ahead still trips the watchdog after `held_stall`.
        let progressed = matches!(
            (waiting_ahead, self.last_ahead),
            (Some(d), Some(prev)) if d < prev
        );
        self.last_ahead = waiting_ahead;
        self.held_since = if held && batch.is_empty() && latest.is_some() {
            if progressed {
                Some(now)
            } else {
                Some(self.held_since.unwrap_or(now))
            }
        } else {
            None
        };
        if changed {
            self.stats.replaces = self.stats.replaces.saturating_add(1);
            let _ = store.publish_window(cursor, &[]);
            if let Some(log) = &self.log {
                log.cleared(cursor);
            }
            let retained: Vec<PendingBlock> = self.history.iter().cloned().collect();
            self.place(store, &queue.epochs, cursor, &retained);
        }
        self.place(store, &queue.epochs, cursor, &batch);
        self.stats.placed = self.stats.placed.saturating_add(
            batch
                .iter()
                .map(|u| u64::try_from(u.block.frame_count()).unwrap_or(0))
                .sum(),
        );
        self.log_window(queue, cursor, now);
        for unit in batch {
            self.history_frames = self.history_frames.saturating_add(unit.block.frame_count());
            self.history.push_back(unit);
        }
        while self.history_frames > store.capacity_frames {
            let Some(old) = self.history.pop_front() else {
                break;
            };
            self.history_frames = self.history_frames.saturating_sub(old.block.frame_count());
        }
    }

    /// How long the queue head has been continuously unplaceable (held for want
    /// of a usable video anchor), or zero when it is not held.
    #[must_use]
    pub fn held_for(&self, now: std::time::Instant) -> std::time::Duration {
        self.held_since.map_or(std::time::Duration::ZERO, |t| {
            now.saturating_duration_since(t)
        })
    }

    /// The raw time of the newest picture while it waits for its audio and nothing
    /// queued can be placed.
    fn waiting_picture(&self) -> Option<i64> {
        self.held_since?;
        match self.map.anchors.back() {
            Some((anchor, Placing::Waiting)) => Some(anchor.raw_pts0_ns),
            _ => None,
        }
    }

    /// Account for an unmappable old head superseded by a video-locked epoch.
    fn discard_unmapped_head(&mut self, queue: &mut DecodedQueue) {
        if let Some(unit) = queue.units.pop_front() {
            queue.frames = queue.frames.saturating_sub(unit.block.frame_count());
            self.stats.skipped = self
                .stats
                .skipped
                .saturating_add(u64::try_from(unit.block.frame_count()).unwrap_or(0));
        }
    }

    /// Find a queued later epoch with a valid video mapping. Do not infer a
    /// mapping from matching raw PTS: replayed timestamps can overlap.
    fn newer_video_epoch(&self, queue: &DecodedQueue, old_epoch: u64, cursor: i64) -> Option<u64> {
        queue.units.iter().rev().find_map(|unit| {
            (unit.epoch > old_epoch
                && matches!(
                    self.map.map(unit.raw_ns, unit.epoch, &queue.epochs, cursor),
                    Mapped::Video(_)
                ))
            .then_some(unit.epoch)
        })
    }

    /// Log which audio span the newest picture goes with, when that is another
    /// span or its delay moved by over a second. `waited_ms` counts from when the
    /// picture was due: negative when it was matched before that.
    fn log_match(&mut self, cursor: i64) {
        let Some((anchor, Placing::Of(owner))) = self.map.anchors.back() else {
            return;
        };
        let same = self.matched.is_some_and(|last| {
            last.epoch == owner.epoch
                && (last.delay_ns - owner.delay_ns).unsigned_abs() <= 1_000_000_000
        });
        if same {
            return;
        }
        self.matched = Some(*owner);
        let due = output_ns_to_frame(anchor.out0_ns, self.map.rate);
        let waited_ms =
            cursor.saturating_sub(due).saturating_mul(1_000) / i64::from(self.map.rate.max(1));
        tracing::info!(
            source = %self.source,
            generation = anchor.generation,
            span = owner.epoch,
            delay_ms = i64::try_from(owner.delay_ns / 1_000_000).unwrap_or(i64::MAX),
            waited_ms,
            "live audio: picture matched to its audio"
        );
    }

    /// Log the window's frame counts every [`STATS_PERIOD`] and start a new one.
    fn log_window(&mut self, queue: &DecodedQueue, cursor: i64, now: std::time::Instant) {
        let since = *self.stats.since.get_or_insert(now);
        if now.saturating_duration_since(since) < STATS_PERIOD {
            return;
        }
        let s = &self.stats;
        tracing::info!(
            source = %self.source,
            decoded_frames = queue.decoded_frames,
            overflow_frames = queue.overflow_frames,
            queued_frames = queue.frames,
            placed = s.placed,
            late = s.late,
            skipped = s.skipped,
            held_steps = s.held_steps,
            generations = s.generations,
            replaces = s.replaces,
            cursor,
            "live audio: placer window"
        );
        self.stats = PlacerStats {
            since: Some(now),
            ..PlacerStats::default()
        };
    }

    /// Write `units` (raw order) at their mapped frames, coalescing only
    /// exactly contiguous runs and skipping blocks wholly behind `cursor`
    /// (late). Overlaps and gaps retain their mapped positions.
    fn place(&self, store: &AudioStore, epochs: &EpochLog, cursor: i64, units: &[PendingBlock]) {
        let channels = store.format().channel_count().max(1);
        let mut run: Vec<f32> = Vec::new();
        let mut run_at: i64 = 0;
        let flush = |run: &mut Vec<f32>, at: i64| {
            if !run.is_empty() {
                if let Ok(block) = AudioBlock::from_interleaved(store.format(), std::mem::take(run))
                {
                    let _ = store.publish_at(at, &block);
                }
            }
        };
        for unit in units {
            let Some(at) = self.map.frame_for(unit.raw_ns, unit.epoch, epochs, cursor) else {
                continue;
            };
            let frames = i64::try_from(unit.block.frame_count()).unwrap_or(i64::MAX);
            if at.saturating_add(frames) <= cursor {
                continue;
            }
            if let Some(log) = &self.log {
                log.placed(at, frames, unit.raw_ns);
            }
            let run_end = run_at.saturating_add(i64::try_from(run.len() / channels).unwrap_or(0));
            if run.is_empty() || at != run_end {
                flush(&mut run, run_at);
                run_at = at;
            }
            run.extend_from_slice(unit.block.interleaved());
        }
        flush(&mut run, run_at);
    }
}

/// Decode on THIS thread into a bounded [`DecodedQueue`] (drop-oldest: a live
/// network read is never stalled), and run a [`Placer`] on a separate thread
/// every 50 ms against the bus cursor and the source's latest video anchor.
///
/// * No usable anchor for a block's clock span: it waits (bounded by age).
///   After [`ANCHOR_WAIT`], all expired blocks drop in one pass; audio remains
///   silent until a usable video anchor arrives.
/// * A raw jump over [`SPLICE_NS`] starts a new clock span: audio after it is
///   only mapped by anchors whose raw time lies in its span.
/// * A new anchor generation re-places the retained unplayed audio.
/// * A stalled input ([`AudioError::Stalled`]) ends the connection and drops
///   queued and placed PCM promptly; a transient decode error is skipped.
///   Finite EOF preserves its valid anchored drain.
///
/// Neither thread is on the output clock and the store is never blocked
/// (invariants #1/#10).
#[allow(clippy::too_many_arguments)] // reason: each input is distinct (decoder, store, stop, anchor source, two bounds, log, source id); a struct would only hide the data flow.
pub fn anchored_publish_loop(
    next: impl FnMut() -> Result<Option<(AudioBlock, multiview_core::time::MediaTime)>>,
    store: &AudioStore,
    stop: &std::sync::atomic::AtomicBool,
    anchor: &(dyn Fn() -> Option<PtsAnchor> + Sync),
    lead: std::time::Duration,
    max_queued: std::time::Duration,
    log: Option<std::sync::Arc<crate::sync_log::SyncLog>>,
    source: &str,
    require_video_anchor: bool,
) {
    anchored_publish_loop_with_stall(
        next,
        store,
        stop,
        anchor,
        lead,
        max_queued,
        log,
        source,
        require_video_anchor,
        HELD_STALL,
    );
}

/// [`anchored_publish_loop`] with an explicit held-stall watchdog bound: when
/// the queue head has been unplaceable for `held_stall`, the connection ends
/// (queued and placed PCM dropped) so the caller reopens the rail. The placer
/// thread only observes the queue; neither thread is on the output clock.
#[allow(clippy::too_many_arguments)] // reason: same distinct inputs as `anchored_publish_loop` plus the watchdog bound.
#[allow(clippy::too_many_lines)] // reason: one explicit two-thread publish path.
pub fn anchored_publish_loop_with_stall(
    mut next: impl FnMut() -> Result<Option<(AudioBlock, multiview_core::time::MediaTime)>>,
    store: &AudioStore,
    stop: &std::sync::atomic::AtomicBool,
    anchor: &(dyn Fn() -> Option<PtsAnchor> + Sync),
    lead: std::time::Duration,
    max_queued: std::time::Duration,
    log: Option<std::sync::Arc<crate::sync_log::SyncLog>>,
    source: &str,
    require_video_anchor: bool,
    held_stall: std::time::Duration,
) {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let rate = store.format().sample_rate().max(1);
    let to_frames = |d: Duration| -> i64 {
        i64::try_from(d.as_nanos().saturating_mul(u128::from(rate)) / 1_000_000_000)
            .unwrap_or(i64::MAX)
    };
    let lead_frames = to_frames(lead);
    let max_queued_frames = usize::try_from(to_frames(max_queued))
        .unwrap_or(usize::MAX)
        .max(1);
    let queue: Mutex<DecodedQueue> = Mutex::new(DecodedQueue::default());
    let producer_done = AtomicBool::new(false);
    let producer_failed = AtomicBool::new(false);
    let stalled = AtomicBool::new(false);

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut placer = Placer::new(rate, lead_frames, ANCHOR_WAIT)
                .with_log(log)
                .with_source(source);
            if require_video_anchor {
                placer = placer.require_video_anchor();
            }
            while !stop.load(Ordering::Acquire) {
                {
                    let mut q = lock(&queue);
                    if producer_done.load(Ordering::Acquire) {
                        if producer_failed.load(Ordering::Acquire) {
                            // A disconnected live source must not hold an old epoch
                            // for another anchor wait, or place it under a new one.
                            q.units.clear();
                            q.frames = 0;
                            // The store may already contain a lead of PCM from
                            // this connection. Do not air it after the failure.
                            let _ = store.publish_window(store.read_cursor(), &[]);
                            return;
                        }
                        if q.is_empty() {
                            return;
                        }
                    }
                    let now = Instant::now();
                    placer.step(store, &mut q, anchor(), store.read_cursor(), now);
                    q.wanted_ns = placer.waiting_picture();
                    let ended = producer_done.load(Ordering::Acquire);
                    if ended && placer.held_for(now) >= ENDED_HOLD {
                        // Placed audio stays: its picture is on the way.
                        return;
                    }
                    if placer.held_for(now) >= held_stall {
                        tracing::warn!(
                            source,
                            decoded_frames = q.decoded_frames,
                            queued_frames = q.frames,
                            held_for = ?held_stall,
                            cause = "queue head unplaceable (placed=0, decoder frozen)",
                            "live audio: rail stalled while the source is ready; reopening the audio connection"
                        );
                        q.units.clear();
                        q.frames = 0;
                        let _ = store.publish_window(store.read_cursor(), &[]);
                        stalled.store(true, Ordering::Release);
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });

        let mut consecutive_errors: u32 = 0;
        while !stop.load(Ordering::Acquire) && !stalled.load(Ordering::Acquire) {
            // A full queue means the decoder is `max_queued` ahead of the
            // picture: wait for the placer to take what is due, never evict it
            // (evicting the front threw away the audio due NOW). This waits on
            // the audio decode thread only; the output clock never waits, and
            // libav's per-read timeout is armed only inside a read.
            // The exception is a picture whose audio is not queued: waiting would
            // keep it out (#734), so the oldest goes until it is here.
            let wait = {
                let q = lock(&queue);
                q.frames >= max_queued_frames && !q.lacks_wanted()
            };
            if wait {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            match next() {
                Ok(Some((block, pts))) => {
                    consecutive_errors = 0;
                    // Eviction sits one second ABOVE the wait threshold, so the
                    // wait always fires first. With the two equal, eviction
                    // held the queue just under the threshold and the wait
                    // never ran. The push eviction remains only as a backstop.
                    let evict_at =
                        max_queued_frames.saturating_add(usize::try_from(rate).unwrap_or(0));
                    lock(&queue).push(block, pts.as_nanos(), rate, evict_at);
                }
                Ok(None) => {
                    tracing::info!(source, "live audio: end of stream; ending connection");
                    break;
                }
                // A stop aborted the read: not a fault of the source.
                Err(_) if stop.load(Ordering::Acquire) => break,
                Err(AudioError::Stalled(reason)) => {
                    tracing::warn!(%reason, "audio decode loop: input stalled; ending connection");
                    producer_failed.store(true, Ordering::Release);
                    break;
                }
                Err(error) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                        tracing::warn!(%error, consecutive_errors, "audio decode loop: repeated decode errors; ending connection");
                        producer_failed.store(true, Ordering::Release);
                        break;
                    }
                    if consecutive_errors == 1 {
                        tracing::warn!(%error, "audio decode loop: decode error; skipping");
                    }
                }
            }
        }
        producer_done.store(true, Ordering::Release);
    });
}

/// Drive `next` (a decoder) on THIS thread and publish its blocks into `store`
/// from a separate **pacer** thread, paced to wall clock by PTS.
///
/// Why two threads: a live HLS read blocks inside libav for a whole segment
/// fetch (3-27 s on a slow origin). When the same thread also slept to pace
/// publication, the next fetch only *started* once playback was within `lead`
/// of the end of the previous segment, so a fetch longer than the 2 s lead could
/// not be ridden out (measured on cnn-na; cnn-usa's gaps remain unexplained).
/// Here the decoder
/// reads as fast as the network delivers into a bounded queue
/// (`max_queued` of audio; while it is full the decoder waits), and the pacer
/// publishes each block when it is within `lead` of its due time. A fetch stall
/// is then absorbed by everything already queued.
///
/// Pacing: anchored at the first block; a backwards PTS or a forward jump more
/// than 5 s past the lead (a discontinuity / skipped segments) re-anchors.
/// A transient decode error is skipped; only [`MAX_CONSECUTIVE_DECODE_ERRORS`]
/// in a row end the connection. Returns at end-of-stream (after the queue has
/// drained into the store) or promptly once `stop` is raised. Neither thread is
/// on the output clock, and the store is never blocked (invariants #1/#10).
#[allow(clippy::too_many_lines)] // Finite and live append pacing share one explicit path.
pub fn paced_publish_loop(
    mut next: impl FnMut() -> Result<Option<(AudioBlock, multiview_core::time::MediaTime)>>,
    store: &AudioStore,
    stop: &std::sync::atomic::AtomicBool,
    lead: std::time::Duration,
    max_queued: std::time::Duration,
) {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    let rate = u128::from(store.format().sample_rate().max(1));
    let max_queued_frames =
        usize::try_from(max_queued.as_nanos().saturating_mul(rate) / 1_000_000_000)
            .unwrap_or(usize::MAX)
            .max(1);
    // (queued blocks, queued frames). Only the decoder and the pacer touch it;
    // neither is the output clock.
    let queue: Mutex<(VecDeque<PendingAudio>, usize)> = Mutex::new((VecDeque::new(), 0));
    let producer_done = AtomicBool::new(false);
    let fatal = AtomicBool::new(false);

    std::thread::scope(|scope| {
        // The pacer: publish each block when it is within `lead` of its due time.
        scope.spawn(|| {
            let mut pace: Option<(Instant, multiview_core::time::MediaTime)> = None;
            loop {
                if stop.load(Ordering::Acquire) || fatal.load(Ordering::Acquire) {
                    return;
                }
                let front = {
                    let q = lock(&queue);
                    q.0.front().map(|b| {
                        let remaining = b.block.frame_count().saturating_sub(b.offset_frames);
                        let pts = chunk_pts(b.pts, b.offset_frames, store.format().sample_rate());
                        (remaining, pts)
                    })
                };
                let Some((_front_frames, pts)) = front else {
                    if producer_done.load(Ordering::Acquire) && lock(&queue).0.is_empty() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let now = Instant::now();
                let wait = match pace {
                    Some((t0, p0)) if pts >= p0 => {
                        let off = u64::try_from(pts.saturating_sub(p0).as_nanos()).unwrap_or(0);
                        let due = t0 + Duration::from_nanos(off);
                        let wait = due.saturating_duration_since(now).saturating_sub(lead);
                        if wait > Duration::from_secs(5) {
                            // A discontinuity: re-anchor rather than sleep through it.
                            pace = Some((now, pts));
                            Duration::ZERO
                        } else {
                            wait
                        }
                    }
                    // First block, or backwards PTS (wrap / discontinuity): (re-)anchor.
                    None | Some(_) => {
                        pace = Some((now, pts));
                        Duration::ZERO
                    }
                };
                if wait > Duration::ZERO {
                    std::thread::sleep(wait.min(Duration::from_millis(20)));
                    continue;
                }
                let block = {
                    let mut q = lock(&queue);
                    // Split finite input into bounded pieces so even one decoder
                    // packet larger than the ring can make progress without overwrite.
                    let piece_limit = if store.is_finite_file() {
                        store.capacity_frames
                    } else {
                        usize::MAX
                    };
                    let Some(front) = q.0.front_mut() else {
                        continue;
                    };
                    let remaining = front
                        .block
                        .frame_count()
                        .saturating_sub(front.offset_frames);
                    let piece_frames = remaining.min(piece_limit);
                    let can_publish =
                        !store.is_finite_file() || store.finite_append_has_room(piece_frames);
                    if can_publish {
                        let (chunk, pts, finished) = match take_audio_chunk(
                            front,
                            piece_frames,
                            store.format().sample_rate(),
                        ) {
                            Ok(chunk) => chunk,
                            Err(error) => {
                                tracing::error!(%error, "audio decode loop: audio chunk invalid");
                                fatal.store(true, Ordering::Release);
                                return;
                            }
                        };
                        q.1 = q.1.saturating_sub(piece_frames);
                        if finished {
                            q.0.pop_front();
                        }
                        Some((chunk, pts))
                    } else {
                        None
                    }
                };
                if store.is_finite_file() && block.is_none() {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                if let Some((block, _pts)) = block {
                    if let Err(error) = store.publish(&block) {
                        // A format mismatch is a programming error (decoder and
                        // store share the canonical format); stop, don't busy-loop.
                        tracing::error!(%error, "audio decode loop: publish rejected; stopping");
                        fatal.store(true, Ordering::Release);
                        return;
                    }
                }
            }
        });

        // The decoder: read as fast as the source delivers, bounded by the queue.
        let mut consecutive_errors: u32 = 0;
        while !stop.load(Ordering::Acquire) && !fatal.load(Ordering::Acquire) {
            if lock(&queue).1 >= max_queued_frames {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            match next() {
                Ok(Some(unit)) => {
                    consecutive_errors = 0;
                    let mut q = lock(&queue);
                    q.1 = q.1.saturating_add(unit.0.frame_count());
                    q.0.push_back(PendingAudio {
                        block: unit.0,
                        pts: unit.1,
                        offset_frames: 0,
                    });
                }
                Ok(None) => break, // end-of-stream: the pacer drains the queue
                // A stop aborted the read: not a fault of the source.
                Err(_) if stop.load(Ordering::Acquire) => break,
                Err(AudioError::Stalled(reason)) => {
                    tracing::warn!(%reason, "audio decode loop: input stalled; ending connection");
                    break;
                }
                Err(error) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                        tracing::warn!(%error, consecutive_errors, "audio decode loop: repeated decode errors; ending connection");
                        break;
                    }
                    if consecutive_errors == 1 {
                        tracing::warn!(%error, "audio decode loop: decode error; skipping");
                    }
                }
            }
        }
        producer_done.store(true, Ordering::Release);
    });
}

#[cfg(test)]
mod resync_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::format::{AudioFormat, ChannelLayout};

    const TICK: usize = 1_600;

    // Construct inside the scope body: the worker must see stop before scope
    // joins it, even when a prefetch or ordering assertion unwinds (#222).
    struct StopOnExit<'a>(&'a std::sync::atomic::AtomicBool);

    impl Drop for StopOnExit<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// #734: audio opens after the picture last anchored, then moves to a clock
    /// that starts far lower. The old anchor says nothing about the new clock, so
    /// it must not place the new audio thousands of seconds in the past.
    #[test]
    fn an_anchor_older_than_the_audio_does_not_follow_it_onto_a_lower_clock() {
        const S: i64 = 1_000_000_000;
        let mut epochs = super::EpochLog::default();
        let mut anchors = super::AnchorMap::new(48_000, 30 * 48_000);
        anchors.observe(Some(super::PtsAnchor {
            generation: 1,
            out0_ns: 100 * S,
            raw_pts0_ns: 7_000 * S,
        }));
        let cursor = 110 * 48_000;
        let first = epochs.push(7_010 * S, 7_011 * S);
        let on_time = super::Mapped::Video(110 * 48_000);
        assert_eq!(anchors.map(7_010 * S, first, &epochs, cursor), on_time);

        let second = epochs.push(40 * S, 41 * S);
        assert_ne!(second, first);
        assert_eq!(
            anchors.map(40 * S, second, &epochs, cursor),
            super::Mapped::None,
            "no picture has anchored the new clock yet"
        );
        assert_eq!(anchors.map(7_010 * S, first, &epochs, cursor), on_time);

        // The picture anchors the new clock: its audio is placed.
        anchors.observe(Some(super::PtsAnchor {
            generation: 2,
            out0_ns: 111 * S,
            raw_pts0_ns: 40 * S,
        }));
        assert_eq!(
            anchors.map(40 * S, second, &epochs, cursor),
            super::Mapped::Video(111 * 48_000)
        );
    }

    /// Plays `spans` of `(raw start, seconds)` one after another, each decoded
    /// `ahead` seconds early in 5 s segments, while the picture of a span is
    /// anchored 2 s before it shows, `into` seconds into it (`None`: never).
    /// Returns the seconds of each span whose audio is on air where its picture is.
    fn heard_with_picture(spans: &[(i64, i64, Option<i64>)], ahead: i64) -> Vec<i64> {
        heard_with_picture_after(spans, ahead, &[])
    }

    /// [`heard_with_picture`] with the picture of span `.0` held back `.1`
    /// seconds, and everything after it with it.
    fn heard_with_picture_after(
        spans: &[(i64, i64, Option<i64>)],
        ahead: i64,
        frozen: &[(usize, i64)],
    ) -> Vec<i64> {
        const S: i64 = 1_000_000_000;
        const RATE: i64 = 48_000;
        const STEP: i64 = RATE / 10;
        let format = AudioFormat::new(48_000, ChannelLayout::Mono);
        let store = AudioStore::timeline(format, 480_000);
        let mut queue = DecodedQueue::default();
        let lead = 3 * RATE;
        let mut placer =
            Placer::new(48_000, lead, std::time::Duration::from_secs(15)).require_video_anchor();
        // (output second it starts at, raw start, length)
        let mut starts = Vec::new();
        let mut at = ahead;
        for (index, (_, len, _)) in spans.iter().enumerate() {
            at += frozen
                .iter()
                .filter(|(span, _)| *span == index)
                .map(|(_, s)| s)
                .sum::<i64>();
            starts.push(at);
            at += len;
        }
        let end = at;
        let mut heard = vec![0; spans.len()];
        let mut latest = None;
        let mut generation = 0;
        for tick in 0..end * 10 {
            // One 100 ms step at output time `tick / 10`.
            for (index, ((raw, len, into), start)) in spans.iter().zip(&starts).enumerate() {
                let level = f32::from(u8::try_from(index + 1).unwrap()) / 100.0;
                for segment in 0..(len + 4) / 5 {
                    if tick == ((start + segment * 5 - ahead) * 10).max(0) {
                        for n in 0..((len - segment * 5) * 10).min(50) {
                            let block =
                                AudioBlock::from_interleaved(format, vec![level; 4_800]).unwrap();
                            let raw_ns = (raw + segment * 5) * S + n * S / 10;
                            queue.push(block, raw_ns, 48_000, 60 * 48_000);
                        }
                    }
                }
                if into.is_some_and(|into| tick == ((start + into - 2) * 10).max(0)) {
                    generation += 1;
                    latest = Some(PtsAnchor {
                        generation,
                        out0_ns: (start + into.unwrap()) * S,
                        raw_pts0_ns: (raw + into.unwrap()) * S,
                    });
                }
            }
            let cursor = tick * STEP;
            placer.step(
                &store,
                &mut queue,
                latest,
                cursor,
                std::time::Instant::now(),
            );
            store.seek_to(cursor);
            let played = store.read(4_800);
            for (index, start) in starts.iter().enumerate() {
                let level = f32::from(u8::try_from(index + 1).unwrap()) / 100.0;
                let shown = tick >= start * 10 && tick < (start + spans[index].1) * 10;
                if shown
                    && played
                        .interleaved()
                        .iter()
                        .all(|s| (s - level).abs() < 1e-6)
                {
                    heard[index] += 1;
                }
            }
        }
        heard.into_iter().map(|tenths| tenths / 10).collect()
    }

    /// #734: every ad of a break starts its clock at the same value. Each ad's
    /// audio plays with its own picture, not where an earlier ad's picture was.
    #[test]
    fn ads_that_restart_the_same_clock_each_play_with_their_own_picture() {
        let programme = (7_000, 60, Some(0));
        let ad = (10, 30, Some(0));
        let heard = heard_with_picture(&[programme, ad, ad, ad, ad, (7_180, 60, Some(0))], 10);
        assert_eq!(heard, [60, 30, 30, 30, 30, 60]);
    }

    /// A second break brings back the clocks of the first, minutes later. Its
    /// first ad is anchored a little into the ad, as after a reconnect.
    #[test]
    fn a_second_break_does_not_reuse_the_pictures_of_the_first() {
        let ad = (10, 30, Some(0));
        let heard = heard_with_picture(
            &[
                (7_000, 60, Some(0)),
                ad,
                ad,
                (7_120, 180, Some(0)),
                (10, 30, Some(4)),
                ad,
                (7_360, 60, Some(0)),
            ],
            10,
        );
        // The first ad's picture is known 2 s into it; its audio starts there.
        assert_eq!(heard, [60, 30, 30, 180, 28, 30, 60]);
    }

    /// Audio that opened again in the middle of a break, as it does with the
    /// fetcher, has only the end of the first ad. The picture is from before that,
    /// and the second ad has its raw time too: it still goes with the first.
    #[test]
    fn audio_reopened_in_a_break_is_not_matched_to_the_next_ad() {
        const S: i64 = 1_000_000_000;
        let mut epochs = super::EpochLog::default();
        let mut anchors = super::AnchorMap::new(48_000, 30 * 48_000);
        anchors.observe(Some(super::PtsAnchor {
            generation: 1,
            out0_ns: 6 * S,
            raw_pts0_ns: 7_001 * S,
        }));
        let _ = epochs.push(7_021 * S, 7_026 * S);
        anchors.settle(&mut epochs, 30 * 48_000);
        anchors.observe(Some(super::PtsAnchor {
            generation: 2,
            out0_ns: 36 * S,
            raw_pts0_ns: 16 * S,
        }));
        let first = epochs.push(21 * S, 26 * S);
        anchors.settle(&mut epochs, 34 * 48_000);
        let second = epochs.push(11 * S, 16 * S);
        anchors.settle(&mut epochs, 39 * 48_000);
        let cursor = 39 * 48_000;
        assert_eq!(
            anchors.map(21 * S, first, &epochs, cursor),
            super::Mapped::Video(41 * 48_000)
        );
        assert_eq!(
            anchors.map(11 * S, second, &epochs, cursor),
            super::Mapped::None
        );
    }

    /// A picture that shows long after its audio arrived, as after two reconnects
    /// in a row, keeps that audio when the next ad on the same clock arrives.
    #[test]
    fn a_picture_keeps_its_audio_when_the_next_ad_arrives() {
        const S: i64 = 1_000_000_000;
        let mut epochs = super::EpochLog::default();
        let mut anchors = super::AnchorMap::new(48_000, 30 * 48_000);
        let first = epochs.push(11 * S, 26 * S);
        anchors.settle(&mut epochs, 35 * 48_000);
        let _ = epochs.push(11 * S, 16 * S);
        anchors.settle(&mut epochs, 40 * 48_000);
        anchors.observe(Some(super::PtsAnchor {
            generation: 1,
            out0_ns: 48 * S,
            raw_pts0_ns: 21 * S,
        }));
        anchors.settle(&mut epochs, 46 * 48_000);
        let second = epochs.push(16 * S, 21 * S);
        let cursor = 47 * 48_000;
        anchors.settle(&mut epochs, cursor);
        assert_eq!(
            anchors.map(21 * S, first, &epochs, cursor),
            super::Mapped::Video(48 * 48_000)
        );
        assert_eq!(
            anchors.map(11 * S, second, &epochs, cursor),
            super::Mapped::None
        );
        // The next ad's own picture is as late as the one before it.
        anchors.observe(Some(super::PtsAnchor {
            generation: 2,
            out0_ns: 53 * S,
            raw_pts0_ns: 11 * S,
        }));
        anchors.settle(&mut epochs, 51 * 48_000);
        assert_eq!(
            anchors.map(16 * S, second, &epochs, 51 * 48_000),
            super::Mapped::Video(58 * 48_000)
        );
    }

    /// Programme shown 11 s after its audio arrived, then the audio of an ad on
    /// the clock from 10 s, whose start arrives 23 s in and more until 32 s.
    fn ad_after_a_programme() -> (super::EpochLog, super::AnchorMap, u64) {
        const S: i64 = 1_000_000_000;
        let mut epochs = super::EpochLog::default();
        let mut anchors = super::AnchorMap::new(48_000, 30 * 48_000);
        let _ = epochs.push(7_000 * S, 7_020 * S);
        anchors.observe(Some(super::PtsAnchor {
            generation: 1,
            out0_ns: 11 * S,
            raw_pts0_ns: 7_000 * S,
        }));
        anchors.settle(&mut epochs, 20 * 48_000);
        let ad = epochs.push(10 * S, 20 * S);
        anchors.settle(&mut epochs, 23 * 48_000);
        for (start, at) in [(20, 28), (25, 32)] {
            assert_eq!(epochs.push(start * S, (start + 5) * S), ad);
            anchors.settle(&mut epochs, at * 48_000);
        }
        (epochs, anchors, ad)
    }

    /// A picture that shows 22 s after its audio arrived, where the one before it
    /// took 11 s: more than `STEADY_NS` apart. Made-up times, not a recording. In
    /// production (#734) six holds ended 12 s after the picture's decoder opened,
    /// which is its 2 s hold and `SETTLE_NS`: nothing had matched until then. The
    /// logs do not show the delays, so not whether this is why.
    #[test]
    fn a_picture_much_later_than_usual_gets_the_audio_that_waits_for_it() {
        const S: i64 = 1_000_000_000;
        let (mut epochs, mut anchors, ad) = ad_after_a_programme();
        anchors.observe(Some(super::PtsAnchor {
            generation: 2,
            out0_ns: 34 * S,
            raw_pts0_ns: 10 * S,
        }));
        let cursor = 32 * 48_000;
        anchors.settle(&mut epochs, cursor);
        assert_eq!(
            anchors.map(10 * S, ad, &epochs, cursor),
            super::Mapped::Video(34 * 48_000)
        );
    }

    /// The same delay is not believed while the audio has stopped arriving: the
    /// picture can be that of the next ad, with its audio still to come.
    #[test]
    fn a_picture_much_later_than_usual_waits_while_no_audio_arrives() {
        const S: i64 = 1_000_000_000;
        let (mut epochs, mut anchors, ad) = ad_after_a_programme();
        anchors.observe(Some(super::PtsAnchor {
            generation: 2,
            out0_ns: 44 * S,
            raw_pts0_ns: 10 * S,
        }));
        let cursor = 42 * 48_000;
        anchors.settle(&mut epochs, cursor);
        assert_eq!(
            anchors.map(10 * S, ad, &epochs, cursor),
            super::Mapped::None
        );
        let next = epochs.push(10 * S, 15 * S);
        anchors.settle(&mut epochs, cursor);
        assert_eq!(
            anchors.map(10 * S, next, &epochs, cursor),
            super::Mapped::Video(44 * 48_000)
        );
        assert_eq!(
            anchors.map(10 * S, ad, &epochs, cursor),
            super::Mapped::None
        );
    }

    /// The end of a recorded break (#734): the programme's clock runs on through
    /// it, 90 s for 93 s of ads, so both sides of it fit the picture that comes
    /// back. The audio's first seconds are missing, so neither has its raw time.
    /// It goes with the side it is next to, whatever the reconnect did to its
    /// delay.
    #[test]
    fn a_picture_back_in_the_programme_goes_with_the_audio_after_the_break() {
        const S: i64 = 1_000_000_000;
        for later in -6..9 {
            let mut epochs = super::EpochLog::default();
            let mut anchors = super::AnchorMap::new(48_000, 30 * 48_000);
            let _ = epochs.push(60_800 * S, 60_849 * S);
            anchors.settle(&mut epochs, 49 * 48_000);
            anchors.observe(Some(super::PtsAnchor {
                generation: 1,
                out0_ns: 58 * S,
                raw_pts0_ns: 60_848 * S,
            }));
            anchors.settle(&mut epochs, 56 * 48_000);
            // Back 93 s later; the first 10 s of audio were thrown away.
            let after = epochs.push(60_949 * S, 60_954 * S);
            anchors.settle(&mut epochs, 157 * 48_000);
            anchors.observe(Some(super::PtsAnchor {
                generation: 2,
                out0_ns: (155 + later) * S,
                raw_pts0_ns: 60_942 * S,
            }));
            for second in 157..190 {
                anchors.settle(&mut epochs, second * 48_000);
            }
            assert_eq!(
                anchors.map(60_950 * S, after, &epochs, 160 * 48_000),
                super::Mapped::Video((163 + later) * 48_000),
                "shown {later} s later"
            );
        }
    }

    /// Audio that opens again after the feed moved into a break knows only the
    /// programme's picture, on another clock. However long it waits, that picture
    /// does not place it; the break's own does.
    #[test]
    fn a_picture_on_another_clock_never_places_audio_that_opened_after_it() {
        const S: i64 = 1_000_000_000;
        let mut epochs = super::EpochLog::default();
        let mut anchors = super::AnchorMap::new(48_000, 30 * 48_000);
        anchors.observe(Some(super::PtsAnchor {
            generation: 1,
            out0_ns: 31 * S,
            raw_pts0_ns: 7_021 * S,
        }));
        let ad = epochs.push(11 * S, 25 * S);
        for now in [37, 42, 60] {
            anchors.settle(&mut epochs, now * 48_000);
            assert_eq!(
                anchors.map(11 * S, ad, &epochs, now * 48_000),
                super::Mapped::None,
                "{now} s"
            );
        }
        anchors.observe(Some(super::PtsAnchor {
            generation: 2,
            out0_ns: 62 * S,
            raw_pts0_ns: 24 * S,
        }));
        anchors.settle(&mut epochs, 60 * 48_000);
        assert_eq!(
            anchors.map(24 * S, ad, &epochs, 60 * 48_000),
            super::Mapped::Video(62 * 48_000)
        );
    }

    /// A feed that stalls and carries on where it was has the same clock, however
    /// long the stall: its sound comes back with its picture, also after a break,
    /// and the ads after it keep theirs. After a stall longer than the audio is
    /// decoded ahead, what arrives before the picture is timed again is late.
    #[test]
    fn a_stalled_feed_gets_its_sound_back_with_its_picture() {
        let spans = [
            (7_000, 60, Some(0)),
            (7_060, 60, Some(0)),
            (10, 30, Some(0)),
            (10, 30, Some(0)),
            (7_180, 60, Some(0)),
            (7_240, 60, Some(0)),
        ];
        for stall in [5, 15, 40] {
            let heard = heard_with_picture_after(&spans, 10, &[(1, stall), (5, stall)]);
            let after = if stall > 10 { 50 } else { 60 };
            assert_eq!(heard, [60, after, 30, 30, 60, after], "{stall} s");
        }
    }

    /// #734, production on 24 December: the picture reconnects into a break and
    /// comes back much nearer the live edge than it was. The audio of the ad it
    /// shows has long arrived, so it plays at once and not after a long silence.
    #[test]
    fn a_picture_that_comes_back_nearer_the_live_edge_has_its_audio_at_once() {
        const S: i64 = 1_000_000_000;
        // Audio arrives 1 s at a time: the programme, then ads on a clock that
        // starts at 10 s again. `(output second it starts to arrive, raw, length)`.
        let spans = [(0, 7_000, 60), (60, 10, 30), (90, 10, 15), (105, 10, 30)];
        // Each picture: `(output second it shows, raw time, audio span)`. The
        // first is 17 s behind the live edge, the others `delay` s.
        for delay in [3, 6, 7] {
            let pictures = [
                (17, 7_000, 0_usize),
                (77 + delay, 10 + 17, 1),
                (90 + delay, 10, 2),
                (105 + delay, 10, 3),
            ];
            let mut epochs = EpochLog::default();
            let mut map = super::AnchorMap::new(48_000, 3 * 48_000);
            let mut ids = Vec::new();
            for now in 0..130_i64 {
                for (start, raw, len) in spans {
                    if (start..start + len).contains(&now) {
                        let at = (raw + now - start) * S;
                        let id = epochs.push(at, at + S);
                        if ids.last() != Some(&id) {
                            ids.push(id);
                        }
                    }
                }
                let shown = pictures.iter().enumerate().rev().find(|(_, p)| p.0 <= now);
                let Some((index, (out, raw, span))) = shown else {
                    continue;
                };
                map.observe(Some(PtsAnchor {
                    generation: u64::try_from(index).unwrap() + 1,
                    out0_ns: out * S,
                    raw_pts0_ns: raw * S,
                }));
                map.settle(&mut epochs, now * 48_000);
                let (_, placing) = map.anchors.back().unwrap();
                let super::Placing::Of(owner) = placing else {
                    panic!("{delay} s: at {now} s picture {index} still waits for its audio");
                };
                assert_eq!(
                    owner.epoch, ids[*span],
                    "{delay} s: at {now} s, picture {index}"
                );
            }
        }
    }

    /// The clocks and lengths of two breaks as the production feed of #734 sent
    /// them on 23 December, with a 3 s and a 2 s item ending them.
    #[test]
    fn the_breaks_of_the_production_feed_play_with_their_own_pictures() {
        let ad = (1, 30, Some(0));
        let spans = [
            (60_790, 60, Some(0)),
            ad,
            ad,
            ad,
            (1, 3, Some(0)),
            (60_939, 537, Some(0)),
            ad,
            ad,
            (1, 2, Some(0)),
            (61_536, 85, Some(0)),
        ];
        // The picture stands still for 5 s when the break starts, 2 s after it.
        for ahead in [8, 12] {
            let frozen = [(1, 5), (5, 2), (6, 5), (9, 2)];
            let heard = heard_with_picture_after(&spans, ahead, &frozen);
            assert_eq!(heard, spans.map(|(_, len, _)| len), "{ahead} s ahead");
        }
    }

    /// The same for other ad lengths, for audio decoded far ahead of the picture
    /// or only just in time, and with the picture frozen for a while at each end
    /// of the break, as while it reconnects.
    #[test]
    fn ads_play_with_their_own_picture_whatever_their_length_and_lead() {
        for len in [10, 15, 30, 60] {
            for ahead in [1, 3, 14] {
                for frozen in [0, 3] {
                    let ad = (10, len, Some(0));
                    let spans = [
                        (7_000, 60, Some(0)),
                        ad,
                        ad,
                        ad,
                        (7_300, 60, Some(0)),
                        ad,
                        ad,
                        (7_500, 60, Some(0)),
                    ];
                    let heard =
                        heard_with_picture_after(&spans, ahead, &[(1, frozen), (4, frozen)]);
                    let want = spans.map(|(_, len, _)| len);
                    // Audio decoded less than 2 s ahead plays from when it arrives.
                    assert!(
                        heard.iter().zip(want).all(|(got, want)| want - got <= 1),
                        "ads of {len} s, {ahead} s ahead, frozen {frozen} s: {heard:?}"
                    );
                }
            }
        }
    }

    /// As above when the demuxer unwrapped the picture onto a later 33-bit cycle
    /// than the audio (#602): each anchor still goes with its own clock.
    #[test]
    fn an_anchor_on_another_wrap_cycle_goes_to_the_span_of_its_own_clock() {
        const S: i64 = 1_000_000_000;
        let mut epochs = super::EpochLog::default();
        let first = epochs.push(7_010 * S, 7_011 * S);
        let second = epochs.push(40 * S, 41 * S);
        for cycles in [-3, -1, 1, 3] {
            let picture = |raw_s: i64| raw_s * S + cycles * super::TS_WRAP_NS;
            assert_eq!(epochs.epoch_of(picture(7_000)), Some(first), "{cycles}");
            assert_eq!(epochs.epoch_of(picture(43)), Some(second), "{cycles}");
        }
    }

    #[test]
    fn latest_pcm_respects_coverage_reordering_eviction_and_playback() {
        let (format, store) = live_store();
        let block = AudioBlock::from_interleaved(format, vec![0.5; 8]).unwrap();
        assert!(store.latest_pcm(100, 0).is_none());
        store.publish_at(200_010, &block).unwrap();
        store.publish_at(200_005, &block).unwrap();
        assert_eq!(store.latest_pcm(100, 0), Some((200_014, vec![0.5; 8])));
        let (_, samples) = store.latest_pcm(100, 1).unwrap();
        assert_eq!(samples.len(), 18);
        assert_eq!(samples.get(8..10), Some([0.0, 0.0].as_slice()));
        assert_eq!(store.latest_pcm(2, 0), Some((200_014, vec![0.5; 4])));
        assert!(store.latest_pcm(0, 0).is_none());
        assert_eq!(store.read_cursor(), 0);
        store.publish_window(210_000, &[]).unwrap();
        assert!(store.latest_pcm(10, 1).is_none());
    }

    #[test]
    fn session_peek_pads_eviction_and_does_not_drain_the_bus() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::new(format, 4);
        store.publish_window(100, &[0.5; 8]).unwrap();
        assert_eq!(store.peek_position(), 100);
        assert_eq!(store.clamp_to_window(200), 104);
        assert_eq!(
            store.peek(99, 3).interleaved(),
            &[0., 0., 0.5, 0.5, 0.5, 0.5]
        );
        assert_eq!(store.peek(103, 2).interleaved(), &[0.5, 0.5, 0., 0.]);
        assert_eq!(store.read_cursor(), 0);
        let generated = AudioStore::line_up_tone(format);
        let block = generated.peek(32, 128);
        assert_eq!(generated.read_cursor(), 0);
        let _ = generated.read(32);
        assert_eq!(generated.read(128).interleaved(), block.interleaved());
    }

    #[test]
    fn session_peek_chaos_keeps_program_cushion_and_exact_samples() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::live(format, 256, 128);
        let reference = AudioStore::live(format, 256, 128);
        std::thread::scope(|scope| {
            for offset in [0, 7, 19, 63] {
                let store = &store;
                scope.spawn(move || {
                    for _ in 0..10_000 {
                        let start = store.peek_position().saturating_sub(offset);
                        assert_eq!(store.peek(start, 32).interleaved().len(), 64);
                    }
                });
            }
            for tick in 0..10_000_u16 {
                if tick % 11 != 0 {
                    let pcm = [f32::from(tick) / 10000.; 64];
                    store.publish_samples(&pcm).unwrap();
                    reference.publish_samples(&pcm).unwrap();
                }
                assert_eq!(
                    store.read(32).interleaved(),
                    reference.read(32).interleaved()
                );
                assert_eq!(store.read_cursor(), reference.read_cursor());
            }
        });
    }

    fn live_store() -> (AudioFormat, AudioStore) {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        (format, AudioStore::live(format, 192_000, 48_000))
    }

    fn tone(format: AudioFormat) -> AudioBlock {
        AudioBlock::from_interleaved(format, vec![0.5f32; TICK * 2]).unwrap()
    }

    fn audible(block: &AudioBlock) -> bool {
        block.interleaved().iter().all(|&s| s != 0.0)
    }

    /// The bus reads every tick whether or not audio has arrived; audio then
    /// arrives at exactly real time. After the cushion fills, nothing is lost.
    #[test]
    fn audio_arriving_after_the_bus_started_is_heard_at_real_time() {
        let (format, store) = live_store();
        for _ in 0..30 {
            let _ = store.read(TICK); // 1 s of output before the source connects
        }
        let block = tone(format);
        let mut heard = 0;
        for _ in 0..300 {
            store.publish(&block).unwrap();
            if audible(&store.read(TICK)) {
                heard += 1;
            }
        }
        assert_eq!(heard, 300 - 30 + 1, "only the 1 s cushion may be silent");
    }

    /// A segment fetch stalls the source for less than the cushion: no gap.
    #[test]
    fn a_stall_shorter_than_the_cushion_is_inaudible() {
        let (format, store) = live_store();
        let block = tone(format);
        for _ in 0..45 {
            store.publish(&block).unwrap(); // 1.5 s buffered
        }
        for tick in 0..40 {
            assert!(audible(&store.read(TICK)), "gap at tick {tick}");
        }
    }

    /// After running dry the store re-buffers, then plays continuously, instead
    /// of chattering on and off one partial block at a time.
    #[test]
    fn running_dry_rebuffers_once_then_plays_without_chatter() {
        let (format, store) = live_store();
        let block = tone(format);
        for _ in 0..31 {
            store.publish(&block).unwrap();
        }
        while audible(&store.read(TICK)) {}
        let mut transitions = 0;
        let mut last = false;
        for _ in 0..120 {
            store.publish(&block).unwrap();
            let now = audible(&store.read(TICK));
            if now != last {
                transitions += 1;
            }
            last = now;
        }
        assert_eq!(
            transitions, 1,
            "silent once while re-buffering, then continuous"
        );
    }

    #[test]
    fn finite_file_delay_resyncs_to_oldest_retained_ramp_and_drains_eof() {
        const TICK25: usize = 1_920;
        const TICK25_I64: i64 = 1_920;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::finite_file(format, 96_000);
        for tick in 0..51 {
            let amplitude = (tick + 1).to_string().parse::<f32>().unwrap() / 100.0;
            store
                .publish(
                    &AudioBlock::from_interleaved(format, vec![amplitude; TICK25 * 2]).unwrap(),
                )
                .unwrap();
        }
        assert_eq!(store.read_cursor(), 0);
        assert_eq!(store.window.load().base(), TICK25_I64);
        // File stores resume at the first contiguous retained sample, not the edge.
        let first = store.read(TICK25);
        assert_eq!(first.interleaved().first().copied(), Some(0.02));
        assert_eq!(store.read_cursor(), TICK25_I64 * 2);
        // Drain every retained tick in order; no skipped interior ramp values.
        for tick in 2..=50 {
            let block = store.read(TICK25);
            let expected = (tick + 1).to_string().parse::<f32>().unwrap() / 100.0;
            assert_eq!(
                block.interleaved().first().copied(),
                Some(expected),
                "tick {tick}"
            );
        }
        let eof = store.read(TICK25);
        assert!(eof.interleaved().iter().all(|sample| *sample == 0.0));
        assert_eq!(store.read_cursor(), 52 * TICK25_I64);
    }

    #[test]
    fn finite_file_pacer_bounds_unread_lead_while_consumer_is_delayed() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};
        const BLOCK: usize = 1_920;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::finite_file(format, 96_000);
        let stop = AtomicBool::new(false);
        let mut tick = 0_i64;
        let next = || {
            let current = tick;
            tick += 1;
            if current == 100 {
                return Ok(None);
            }
            let level = (current + 1).to_string().parse::<f32>().unwrap() / 101.0;
            let pts = multiview_core::time::MediaTime::from_nanos(current * 40_000_000);
            Ok(Some((
                AudioBlock::from_interleaved(format, vec![level; BLOCK * 2])?,
                pts,
            )))
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                paced_publish_loop(
                    next,
                    &store,
                    &stop,
                    Duration::from_secs(2),
                    Duration::from_secs(20),
                );
            });
            let stop_on_exit = StopOnExit(&stop);
            // Delay the consumer while the off-clock writer reaches its bounded lead.
            std::thread::sleep(Duration::from_millis(700));
            let start = std::time::Instant::now();
            let tick_duration = Duration::from_millis(40);
            let mut last = 0.0_f32;
            let mut audible_ticks: u32 = 0;
            // A generous wall-clock budget (not the original 8 s): on a loaded CI
            // runner (observed: `macos-latest`, many tests scheduled
            // concurrently) a *relative* `sleep(40ms)` after every one of ~98
            // reads compounds scheduler overshoot across the whole loop, so a
            // fixed tight budget like 8 s is itself timing-fragile, not the
            // ordering/completion behaviour the assertions below verify.
            let budget = Duration::from_secs(25);
            while start.elapsed() < budget && audible_ticks < 100 {
                let block = store.read(BLOCK);
                let level = block.interleaved().first().copied().unwrap_or(0.0);
                if level == 0.0 {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                assert!(
                    level > last,
                    "file ramp must remain ordered: {last} -> {level}"
                );
                last = level;
                audible_ticks += 1;
                // Pace the next read against an ABSOLUTE per-tick deadline from
                // `start`, not a fixed relative sleep each iteration: a relative
                // sleep's overshoot compounds linearly over ~100 iterations under
                // CI load, while scheduling against `start + tick_duration *
                // audible_ticks` lets a late consumer catch back up instead
                // (same pattern as `a_slow_segment_fetch_does_not_gap_the_paced_audio`
                // above, which schedules its reads the same way).
                if let Some(d) =
                    (start + tick_duration * audible_ticks).checked_duration_since(Instant::now())
                {
                    std::thread::sleep(d);
                }
            }
            drop(stop_on_exit);
            assert!(
                audible_ticks >= 98,
                "must drain the full four-second file, got {audible_ticks} ticks"
            );
        });
    }

    #[test]
    fn oversized_file_block_chunks_preserve_samples_and_absolute_pts() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let capacity = 96_000;
        for frames in [capacity + 1, capacity * 2 + 17] {
            let samples: Vec<f32> = (0..frames * 2)
                .map(|i| i.to_string().parse::<f32>().unwrap())
                .collect();
            let block = AudioBlock::from_interleaved(format, samples.clone()).unwrap();
            let original_pts = multiview_core::time::MediaTime::from_nanos(123_456_789);
            let mut pending = PendingAudio {
                block,
                pts: original_pts,
                offset_frames: 0,
            };
            let mut emitted = Vec::new();
            let mut total = 0;
            while pending.offset_frames < frames {
                let (chunk, pts, done) = take_audio_chunk(&mut pending, capacity, 48_000).unwrap();
                assert!(chunk.frame_count() <= capacity);
                assert_eq!(
                    pts,
                    chunk_pts(original_pts, total, 48_000),
                    "each chunk PTS derives from absolute frame offset"
                );
                total += chunk.frame_count();
                emitted.extend_from_slice(chunk.interleaved());
                assert_eq!(done, pending.offset_frames == frames);
            }
            assert_eq!(total, frames);
            assert_eq!(
                emitted, samples,
                "split must neither lose nor duplicate samples"
            );
        }
    }

    #[test]
    fn oversized_file_wait_is_stop_cancellable() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let capacity = 96_000;
        let store = AudioStore::finite_file(format, capacity);
        let stop = AtomicBool::new(false);
        let oversized =
            AudioBlock::from_interleaved(format, vec![0.25; (capacity * 2 + 1) * 2]).unwrap();
        let mut emitted = false;
        let next = || {
            if emitted {
                Ok(None)
            } else {
                emitted = true;
                Ok(Some((
                    oversized.clone(),
                    multiview_core::time::MediaTime::ZERO,
                )))
            }
        };
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                paced_publish_loop(next, &store, &stop, Duration::ZERO, Duration::from_secs(20));
            });
            let stop_on_exit = StopOnExit(&stop);
            let deadline = Instant::now() + Duration::from_secs(2);
            while store.buffered_frames() < capacity && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(store.buffered_frames(), capacity);
            drop(stop_on_exit);
            worker
                .join()
                .expect("stop must release paced worker promptly");
        });
    }

    /// A live HLS source: each 1 s "segment" takes 0.8 s to fetch (a slow
    /// origin; real time is kept on average). The decoder must start the next
    /// fetch while the previous segment is still being paced out, so the bus
    /// never runs dry. (Regression: pacing sleeps on the decode thread deferred
    /// every fetch until playback was within the lead of the end, so a fetch
    /// longer than the lead was heard as a gap.)
    #[test]
    fn a_slow_segment_fetch_does_not_gap_the_paced_audio() {
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::live(format, 192_000, 14_400); // 0.3 s cushion
        let stop = AtomicBool::new(false);
        let block_frames = 4_800; // 100 ms
        let mut n: i64 = 0;
        let next = || {
            if n % 10 == 0 {
                std::thread::sleep(Duration::from_millis(800)); // fetch segment
            }
            let pts = multiview_core::time::MediaTime::from_nanos(n * 100_000_000);
            n += 1;
            let block = AudioBlock::from_interleaved(format, vec![0.5f32; block_frames * 2])?;
            Ok(Some((block, pts)))
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                paced_publish_loop(
                    next,
                    &store,
                    &stop,
                    Duration::from_millis(500),
                    Duration::from_secs(20),
                );
            });
            let stop_on_exit = StopOnExit(&stop);
            // Prime one segment beyond the live cushion before going on-air.
            // The 800 ms fetch remains longer than the 500 ms pacing lead.
            let deadline = Instant::now() + Duration::from_secs(10);
            while store.buffered_frames() < 48_000 + 14_400 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                store.buffered_frames() >= 48_000 + 14_400,
                "startup prefetch did not fill"
            );
            let start = Instant::now();
            let tick = Duration::from_nanos(1_000_000_000 / 30);
            let mut started = false;
            let mut gaps = 0;
            for i in 1..=180u32 {
                if let Some(d) = (start + tick * i).checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
                let heard = audible(&store.read(TICK));
                if heard {
                    started = true;
                } else if started {
                    gaps += 1;
                }
            }
            drop(stop_on_exit);
            assert!(started, "audio never started");
            assert_eq!(gaps, 0, "silent ticks after audio started");
        });
    }

    const SEC: i64 = 1_000_000_000;
    const RATE: i64 = 48_000;

    fn anchor(generation: u64, out0_ns: i64, raw0_ns: i64) -> PtsAnchor {
        PtsAnchor {
            generation,
            out0_ns,
            raw_pts0_ns: raw0_ns,
        }
    }

    /// A deterministic sample ramp that exposes frame placement and channel order.
    fn ramp(format: AudioFormat, start: f32, frames: usize) -> AudioBlock {
        let channels = format.channel_count();
        let samples = (0..frames)
            .flat_map(|frame| {
                (0..channels).map(move |channel| {
                    start
                        + f32::from(u16::try_from(frame).unwrap()) * 0.01
                        + f32::from(u16::try_from(channel).unwrap()) * 10.0
                })
            })
            .collect();
        AudioBlock::from_interleaved(format, samples).unwrap()
    }

    /// The placer must retain the earliest mapped start when it coalesces
    /// blocks; it must not concatenate shifted blocks as though their starts
    /// matched. One-frame timestamp offsets can mean a deliberate overlap or gap
    /// on the video timeline, not an instruction to move samples.
    #[test]
    fn placer_coalescing_preserves_exact_mapped_starts_and_channels() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let anchor = anchor(1, 10 * SEC, 100 * SEC);
        let frames = 16;
        for offset in [-3_i64, -2, -1, 0, 1, 2, 3] {
            let store = AudioStore::timeline(format, 128);
            let mut queue = DecodedQueue::default();
            let first_raw = 100 * SEC;
            let second_raw = first_raw
                + (i64::try_from(frames).unwrap() + offset)
                    .saturating_mul(SEC)
                    .saturating_add(RATE - 1)
                    / RATE;
            queue.push(ramp(format, 0.0, frames), first_raw, 48_000, usize::MAX);
            queue.push(ramp(format, 100.0, frames), second_raw, 48_000, usize::MAX);
            let mut placer = Placer::new(48_000, 128, std::time::Duration::from_secs(15));
            let first_at = video_frame(&anchor, first_raw);
            placer.step(
                &store,
                &mut queue,
                Some(anchor),
                first_at,
                std::time::Instant::now(),
            );

            let second_at = video_frame(&anchor, second_raw);
            let end = (first_at + i64::try_from(frames).unwrap())
                .max(second_at + i64::try_from(frames).unwrap());
            for at in first_at.min(second_at)..end {
                let expected = if at >= second_at && at < second_at + i64::try_from(frames).unwrap()
                {
                    let source = usize::try_from(at - second_at).unwrap();
                    let value = f32::from(u16::try_from(source).unwrap()) * 0.01;
                    (100.0 + value, 110.0 + value)
                } else if at >= first_at && at < first_at + i64::try_from(frames).unwrap() {
                    let source = usize::try_from(at - first_at).unwrap();
                    let value = f32::from(u16::try_from(source).unwrap()) * 0.01;
                    (value, 10.0 + value)
                } else {
                    (0.0, 0.0)
                };
                store.seek_to(at);
                let actual = store.read(1).interleaved().to_vec();
                assert_eq!(
                    actual,
                    vec![expected.0, expected.1],
                    "offset={offset}, frame_at={at}, mapped starts={first_at}/{second_at}"
                );
            }
            let second_tail = second_at + i64::try_from(frames).unwrap() - 1;
            store.seek_to(second_tail);
            let tail = store.read(1).interleaved().to_vec();
            let tail_value = f32::from(u16::try_from(frames - 1).unwrap()) * 0.01;
            assert_eq!(
                tail,
                vec![100.0 + tail_value, 110.0 + tail_value],
                "offset={offset}: second block tail"
            );
        }
    }

    /// Small timestamp offsets must not accumulate as the run grows. Each
    /// block keeps its own video-mapped start, including overwrites and holes.
    #[test]
    fn placer_repeated_offsets_do_not_drift_or_unlock() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let anchor = anchor(1, 10 * SEC, 100 * SEC);
        let first_at = video_frame(&anchor, anchor.raw_pts0_ns);
        let frames = 8;
        let mut expected = vec![0.0; 64 * frames * 2];
        let store = AudioStore::timeline(format, 1024);
        let mut queue = DecodedQueue::default();
        for index in 0..64 {
            let offset = [0_i64, 1, -1, 2, -2, 3, -3][index % 7];
            let mapped = i64::try_from(index * frames).unwrap() + offset;
            let raw_ns = anchor.raw_pts0_ns + (mapped * SEC + RATE - 1) / RATE;
            let actual_at = video_frame(&anchor, raw_ns);
            assert_eq!(actual_at, first_at + mapped);
            let block = ramp(format, f32::from(u16::try_from(index + 1).unwrap()), frames);
            let start = usize::try_from(mapped).unwrap() * 2;
            expected[start..start + frames * 2].copy_from_slice(block.interleaved());
            queue.push(block, raw_ns, 48_000, usize::MAX);
        }
        let mut placer = Placer::new(48_000, 1024, std::time::Duration::from_secs(15));
        placer.step(
            &store,
            &mut queue,
            Some(anchor),
            first_at,
            std::time::Instant::now(),
        );
        assert_eq!(placer.locked, Some(true));
        assert!(
            placer.map.unlocked.is_empty(),
            "audio must remain video-locked"
        );
        assert!(queue.is_empty());
        store.seek_to(first_at);
        assert_eq!(store.read(expected.len() / 2).interleaved(), expected);
    }

    /// Where VIDEO puts a frame at raw `p` under the generation in force for it
    /// (`LiveStamper`: `at = out0 + (p - raw_pts0)`), as an output frame.
    fn video_frame(a: &PtsAnchor, p: i64) -> i64 {
        output_ns_to_frame(a.out0_ns + (p - a.raw_pts0_ns), 48_000)
    }

    /// 100 ms blocks whose samples encode their own raw time in ms, so a read
    /// of the store tells which raw instant plays at that output frame.
    fn stamped(format: AudioFormat, raw_ns: i64) -> AudioBlock {
        let ms = ms_of(raw_ns);
        AudioBlock::from_interleaved(format, vec![ms; 4_800 * 2]).unwrap()
    }

    /// `ns` in whole ms as `f32` (exact: every test value is < 2^24 ms).
    fn ms_of(ns: i64) -> f32 {
        f32::from(u16::try_from(ns / 1_000_000 / 100).unwrap()) * 100.0
            + f32::from(u16::try_from(ns / 1_000_000 % 100).unwrap())
    }

    fn raw_at(store: &AudioStore, frame: i64) -> f32 {
        store.seek_to(frame);
        store.read(1).interleaved()[0]
    }

    /// Feed `raws` (ns) as 100 ms blocks and run placer steps while video
    /// publishes `anchors` (in order, one per step) with the cursor at `cursor`.
    fn run(raws: &[i64], anchors: &[PtsAnchor], cursor: i64) -> AudioStore {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut q = DecodedQueue::default();
        for &r in raws {
            q.push(stamped(format, r), r, 48_000, usize::MAX);
        }
        let mut placer = Placer::new(48_000, 3 * RATE, std::time::Duration::from_secs(15));
        let now = std::time::Instant::now();
        for a in anchors {
            placer.step(&store, &mut q, Some(*a), cursor, now);
        }
        store
    }

    #[test]
    fn output_time_converts_to_a_store_frame_exactly() {
        assert_eq!(
            anchor(1, 12 * SEC, 1_000 * SEC).frame_for(1_000 * SEC + SEC / 2, 48_000),
            12 * RATE + 24_000
        );
    }

    /// Audio at raw p plays at the output frame where video showed raw p, and
    /// after a re-anchor (reconnect: video moved 1.5 s later on the output
    /// timeline) the not-yet-played audio moves with it, with no change before
    /// the step.
    /// #602: audio on a different 33-bit wrap cycle than its video anchor must
    /// still map next to the picture, not ~1.37e10 frames behind.
    #[test]
    fn audio_on_another_pts_wrap_cycle_maps_near_the_anchor() {
        for cycles in [-3_i64, -1, 1, 3] {
            let a = anchor(1, 5 * SEC, 1_000 * SEC);
            let raw = 1_000 * SEC + SEC + cycles * TS_WRAP_NS;
            assert_eq!(a.frame_for(raw, 48_000), 6 * RATE, "cycles={cycles}");
        }
        // Just under half a period is real skew: untouched. Extremes don't panic.
        let half_wrap = i128::from(TS_WRAP_NS / 2);
        assert_eq!(wrap_reduce_ns(half_wrap), half_wrap);
        assert_eq!(wrap_reduce_ns(-half_wrap), -half_wrap);
        let _ = (
            wrap_reduce_ns(i128::from(i64::MIN)),
            wrap_reduce_ns(i128::from(i64::MAX)),
        );
        // End to end: a late-dropping placer must place, not drop, wrapped audio.
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 20 * 48_000);
        let mut queue = DecodedQueue::default();
        let raw = 1_000 * SEC + 3 * TS_WRAP_NS;
        queue.push(
            AudioBlock::from_interleaved(format, vec![0.5; 4_800 * 2]).unwrap(),
            raw,
            48_000,
            DECODED_QUEUE_CAP,
        );
        let mut placer = Placer::new(48_000, 16 * RATE, std::time::Duration::from_secs(1))
            .require_video_anchor();
        placer.step(
            &store,
            &mut queue,
            Some(anchor(1, 0, 1_000 * SEC)),
            0,
            std::time::Instant::now(),
        );
        assert_eq!(placer.stats.late, 0, "wrapped audio dropped as late");
    }

    #[test]
    fn placer_keeps_audio_before_successor_in_the_resolved_wrap_cycle() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 20 * 48_000);
        let raw = 5 * SEC;
        let cursor = output_ns_to_frame(TS_WRAP_NS + raw, 48_000);
        store.seek_to(cursor);
        let mut queue = DecodedQueue::default();
        let mut placer = Placer::new(48_000, 3 * RATE, ANCHOR_WAIT).require_video_anchor();
        let now = std::time::Instant::now();
        placer.step(&store, &mut queue, Some(anchor(1, 0, 0)), cursor, now);

        let block = stamped(format, raw);
        queue.push(block.clone(), raw, 48_000, DECODED_QUEUE_CAP);
        placer.step(
            &store,
            &mut queue,
            Some(anchor(2, 10 * SEC, 10 * SEC)),
            cursor,
            now,
        );
        assert_eq!(placer.stats.skipped, 0, "successor starts after this audio");
        assert_eq!(placer.stats.late, 0);
        assert_eq!(placer.stats.placed, 4_800);
        assert_eq!(placer.locked, Some(true));
        assert!(queue.is_empty());
        assert_eq!(store.read(4_800).interleaved(), block.interleaved());
    }

    #[test]
    fn placer_uses_new_video_mapping_after_demux_changes_wrap_cycle() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 20 * 48_000);
        let mut queue = DecodedQueue::default();
        let mut placer = Placer::new(48_000, 3 * RATE, ANCHOR_WAIT).require_video_anchor();
        let now = std::time::Instant::now();
        let raw = 9_538 * SEC;
        let old = anchor(1, 0, raw + TS_WRAP_NS);
        let new = anchor(2, 3 * SEC, raw + 5 * SEC);
        // Video skips two seconds and returns on a lower demux wrap cycle.
        // Audio continues to use the higher cycle, in the original audio span.
        queue.push(
            stamped(format, 0),
            old.raw_pts0_ns,
            48_000,
            DECODED_QUEUE_CAP,
        );
        placer.step(&store, &mut queue, Some(old), 0, now);
        let cursor = 3 * RATE;
        store.seek_to(cursor);
        let skipped = raw + TS_WRAP_NS + 4 * SEC;
        let kept = raw + TS_WRAP_NS + 5 * SEC;
        let block = stamped(format, 5 * SEC);
        queue.push(stamped(format, 4 * SEC), skipped, 48_000, DECODED_QUEUE_CAP);
        queue.push(block.clone(), kept, 48_000, DECODED_QUEUE_CAP);
        placer.step(&store, &mut queue, Some(new), cursor, now);
        assert_eq!(
            placer.stats.skipped, 4_800,
            "only the missing picture's audio is skipped"
        );
        assert_eq!(placer.stats.placed, 9_600);
        assert_eq!(placer.stats.late, 0);
        assert!(queue.is_empty());
        assert_eq!(store.read(4_800).interleaved(), block.interleaved());
    }

    #[test]
    fn old_anchor_does_not_reappear_after_a_full_wrap_without_remaps() {
        let mut epochs = EpochLog::default();
        let epoch = epochs.push(0, TS_WRAP_NS + 2 * SEC);
        let mut map = AnchorMap::new(48_000, 30 * RATE);
        map.observe(Some(anchor(1, 0, 0)));
        map.settle(&mut epochs, 0);
        map.observe(Some(anchor(2, 98 * SEC, 100 * SEC)));
        map.settle(&mut epochs, 98 * RATE);

        let cursor = output_ns_to_frame(TS_WRAP_NS - SEC, 48_000);
        let raw = TS_WRAP_NS + SEC;
        assert_eq!(map.map(raw, epoch, &epochs, cursor), Mapped::Video(cursor));
        assert_eq!(map.ahead_by(raw, epoch, &epochs, cursor), Some(0));
    }

    #[test]
    fn placer_locks_audio_exactly_three_pts_wraps_behind_video() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 20 * 48_000);
        let raw = 1_000 * SEC;
        let video = anchor(1, 5 * SEC, raw + 3 * TS_WRAP_NS);
        let cursor = video_frame(&video, video.raw_pts0_ns);
        store.seek_to(cursor);
        let block = stamped(format, raw);
        let mut queue = DecodedQueue::default();
        queue.push(block.clone(), raw, 48_000, DECODED_QUEUE_CAP);
        let mut placer = Placer::new(48_000, 3 * RATE, ANCHOR_WAIT).require_video_anchor();
        placer.step(
            &store,
            &mut queue,
            Some(video),
            cursor,
            std::time::Instant::now(),
        );
        let Mapped::Video(at) = placer.map.map(raw, 0, &queue.epochs, cursor) else {
            panic!("audio three wraps behind did not lock to video");
        };
        assert_eq!(cursor - at, 0, "behind_frames");
        assert_eq!(placer.stats.placed, 4_800);
        assert_eq!(placer.stats.late, 0);
        assert_eq!(placer.stats.skipped, 0);
        assert!(queue.is_empty());
        assert_eq!(store.read(4_800).interleaved(), block.interleaved());
    }

    #[test]
    fn reconnect_after_pts_wrap_preserves_true_lateness() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let before_wrap = 95_174_116_266_667;
        let reopened = 244_382_577_778;
        let offset = 1_000 * SEC;
        // Both anchors describe the same clock phase. The stale anchor is
        // from the preceding cycle of a continuous video clock, over a wrap
        // period old; its raw PTS differs from the reopened PTS by > half a wrap.
        let videos = [
            anchor(1, offset + before_wrap - TS_WRAP_NS, before_wrap),
            anchor(2, offset + before_wrap, before_wrap),
        ];
        let true_behind = 192_768;
        let cursor = output_ns_to_frame(offset + TS_WRAP_NS + reopened, 48_000) + true_behind;

        let [stale, recent] = videos.map(|video| {
            // The output bus has advanced the same store to cursor while the
            // decoder connection was down. Only the queue and placer start fresh.
            let store = AudioStore::timeline(format, 20 * 48_000);
            store.seek_to(cursor);
            let cursor = store.read_cursor();
            let mut queue = DecodedQueue::default();
            queue.push(
                stamped(format, reopened),
                reopened,
                48_000,
                DECODED_QUEUE_CAP,
            );
            let mut placer = Placer::new(48_000, 3 * RATE, ANCHOR_WAIT).require_video_anchor();
            placer.step(
                &store,
                &mut queue,
                Some(video),
                cursor,
                std::time::Instant::now(),
            );
            assert!(queue.is_empty());
            assert_eq!(placer.locked, Some(true));
            assert_eq!(
                placer.stats.late, 4_800,
                "genuinely late audio must be dropped"
            );
            let Mapped::Video(at) = placer.map.map(reopened, 0, &queue.epochs, cursor) else {
                panic!("reopened audio did not lock to video");
            };
            cursor - at
        });
        assert_eq!(
            (stale, recent),
            (true_behind, true_behind),
            "behind_frames: stale={stale}, recent={recent}"
        );
    }

    #[test]
    fn audio_at_pts_p_lands_where_video_put_pts_p_across_a_re_anchor() {
        let raws: Vec<i64> = (0..40).map(|i| 100 * SEC + i * SEC / 10).collect();
        let g1 = anchor(1, 20 * SEC, 100 * SEC);
        let cursor = 20 * RATE;
        let store = run(&raws, &[g1], cursor);
        for p in [100 * SEC, 101 * SEC, 102 * SEC + SEC / 2] {
            assert_eq!(raw_at(&store, video_frame(&g1, p)), ms_of(p), "p={p}");
        }
        // Re-anchor rebased at raw 101 s: video now shows raw 101 s at 22.5 s.
        let g2 = anchor(2, 22 * SEC + SEC / 2, 101 * SEC);
        let store = run(&raws, &[g1, g2], cursor);
        for p in [101 * SEC, 102 * SEC, 102 * SEC + 7 * SEC / 10] {
            assert_eq!(raw_at(&store, video_frame(&g2, p)), ms_of(p), "after p={p}");
        }
        assert_eq!(
            raw_at(&store, video_frame(&g1, 100 * SEC + SEC / 2)),
            100_500.0,
            "before the step"
        );
    }

    /// Managed buffering steps: +1 frame period repeats 33 ms of audio where
    /// video held a frame; every sample still lands where video put its raw time.
    #[test]
    fn a_one_frame_delay_step_keeps_lock_on_both_sides() {
        let raws: Vec<i64> = (0..30).map(|i| 50 * SEC + i * SEC / 10).collect();
        let period = 33_366_667;
        let g1 = anchor(7, 40 * SEC, 50 * SEC);
        let g2 = anchor(8, 40 * SEC + SEC + period, 51 * SEC);
        let store = run(&raws, &[g1, g2], 40 * RATE);
        assert_eq!(
            raw_at(&store, video_frame(&g1, 50 * SEC + SEC / 2)),
            50_500.0
        );
        assert_eq!(raw_at(&store, video_frame(&g2, 52 * SEC)), 52_000.0);
    }

    /// A splice (>10 s raw jump, absorbed by the video normalizer): audio after
    /// it is held until video anchors the new clock, never mapped through the
    /// old raw origin, then lands where video put it.
    #[test]
    fn audio_after_a_splice_lands_where_video_put_it() {
        for jump in [500 * SEC, 5 * SEC] {
            let mut raws: Vec<i64> = (0..10).map(|i| 100 * SEC + i * SEC / 10).collect();
            raws.extend((0..20).map(|i| jump + i * SEC / 10));
            let g1 = anchor(1, 20 * SEC, 100 * SEC);
            let cursor = 20 * RATE;
            // Video has not reached the splice: post-splice audio is not placed.
            let store = run(&raws, &[g1], cursor);
            assert_eq!(
                raw_at(&store, video_frame(&g1, 100 * SEC + SEC / 2)),
                100_500.0
            );
            assert_eq!(
                raw_at(&store, 21 * RATE + 1_000),
                0.0,
                "post-splice audio must wait (jump {jump})"
            );
            // Video crosses the splice and publishes a mapping for the new clock.
            let g2 = anchor(2, 21 * SEC, jump);
            let store = run(&raws, &[g1, g2], cursor);
            assert_eq!(
                raw_at(&store, video_frame(&g1, 100 * SEC + SEC / 2)),
                100_500.0,
                "pre-splice (jump {jump})"
            );
            for p in [jump, jump + SEC, jump + 3 * SEC / 2] {
                assert_eq!(
                    raw_at(&store, video_frame(&g2, p)),
                    ms_of(p),
                    "post-splice p={p}"
                );
            }
        }
    }

    /// Video anchored minutes ago and has been healthy since, so it has published
    /// nothing new; audio connects (or reconnects) now. The old anchor still
    /// holds on the same clock, so audio must lock to it, not wait and then play
    /// unlocked at an arbitrary offset.
    #[test]
    fn audio_connecting_after_video_locks_to_the_older_anchor() {
        let g1 = anchor(1, 20 * SEC, 100 * SEC);
        let raws: Vec<i64> = (0..30).map(|i| 400 * SEC + i * SEC / 10).collect();
        let store = run(&raws, &[g1], 320 * RATE);
        for p in [400 * SEC, 401 * SEC, 402 * SEC] {
            assert_eq!(raw_at(&store, video_frame(&g1, p)), ms_of(p), "p={p}");
        }
    }

    /// The same when audio is behind video: video re-anchored at a raw time past
    /// everything audio has decoded so far.
    #[test]
    fn audio_behind_the_newest_anchor_still_locks() {
        let g1 = anchor(1, 330 * SEC, 410 * SEC);
        let raws: Vec<i64> = (0..30).map(|i| 400 * SEC + i * SEC / 10).collect();
        let store = run(&raws, &[g1], 320 * RATE);
        assert_eq!(
            raw_at(&store, video_frame(&g1, 401 * SEC)),
            ms_of(401 * SEC)
        );
    }

    /// A splice under the 30 s sanity limit: the old anchor still maps near the
    /// cursor, so only span membership stops audio past the jump using it.
    #[test]
    fn audio_past_a_short_splice_does_not_use_the_old_anchor() {
        let mut raws: Vec<i64> = (0..10).map(|i| 100 * SEC + i * SEC / 10).collect();
        raws.extend((0..10).map(|i| 120 * SEC + i * SEC / 10));
        let g1 = anchor(1, 20 * SEC, 100 * SEC);
        let store = run(&raws, &[g1], 20 * RATE);
        assert_eq!(raw_at(&store, video_frame(&g1, 120 * SEC)), 0.0);
    }

    /// Audio from its own (slow) connection is more than the far limit behind
    /// the picture. It must be dropped as late, never held and then played
    /// unlocked: an unlocked re-seat plays it seconds behind the picture.
    #[test]
    fn lagging_audio_with_a_video_anchor_is_dropped_never_played_unlocked() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut q = DecodedQueue::default();
        // Video shows raw 160 s at 60 s; this audio is raw 100-102 s (60 s late).
        let g1 = anchor(1, 60 * SEC, 160 * SEC);
        for i in 0..20 {
            let r = 100 * SEC + i * SEC / 10;
            q.push(stamped(format, r), r, 48_000, usize::MAX);
        }
        let mut placer = Placer::new(48_000, 3 * RATE, std::time::Duration::from_secs(15));
        let t0 = std::time::Instant::now();
        placer.step(&store, &mut q, Some(g1), 60 * RATE, t0);
        placer.step(
            &store,
            &mut q,
            Some(g1),
            60 * RATE,
            t0 + std::time::Duration::from_secs(16),
        );
        assert!(q.is_empty(), "late audio must drain, not wait");
        assert_eq!(store.buffered_frames(), 0, "late audio must not be placed");
    }

    /// No audio airs without a video anchor. Once video anchors, audio follows
    /// its raw clock across a later 5.6 s gap close.
    #[test]
    fn silent_audio_locks_when_video_anchors_and_follows_later_generations() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut q = DecodedQueue::default();
        for i in 0..200 {
            let r = 500 * SEC + i * SEC / 10;
            q.push(stamped(format, r), r, 48_000, usize::MAX);
        }
        let mut placer = Placer::new(48_000, 3 * RATE, std::time::Duration::from_secs(15));
        let t0 = std::time::Instant::now();
        placer.step(&store, &mut q, None, 10 * RATE, t0);
        placer.step(
            &store,
            &mut q,
            None,
            10 * RATE,
            t0 + std::time::Duration::from_secs(14),
        );
        assert_eq!(store.buffered_frames(), 0, "no unlocked audio may air");
        assert_eq!(raw_at(&store, 13 * RATE), 0.0, "silence before video lock");
        // Video anchors: raw 501 s at 14 s.
        let g1 = anchor(1, 14 * SEC, 501 * SEC);
        placer.step(
            &store,
            &mut q,
            Some(g1),
            12 * RATE,
            t0 + std::time::Duration::from_secs(14),
        );
        assert_eq!(
            raw_at(&store, video_frame(&g1, 502 * SEC)),
            ms_of(502 * SEC),
            "locked after video anchors"
        );
        // Gap close: video skips 5.6 s of media; raw 508.6 s now shows at 16 s.
        let g2 = anchor(2, 16 * SEC, 508 * SEC + 6 * SEC / 10);
        placer.step(
            &store,
            &mut q,
            Some(g2),
            14 * RATE,
            t0 + std::time::Duration::from_secs(18),
        );
        assert_eq!(
            raw_at(&store, video_frame(&g2, 509 * SEC)),
            ms_of(509 * SEC),
            "audio follows the gap close"
        );
    }

    /// msnow: the decoder reads faster than real time (the fetcher serves
    /// whole 9.2 s segments from memory), so it fills the 20 s queue, and the
    /// old loop then evicted the queue FRONT, the audio due NOW, on every
    /// block. Measured in a 5 min run: 13.5 M frames decoded vs 4.6 M placed,
    /// with zero late or skipped drops. Here the decoder offers 40 s at once;
    /// the audio due now must be placed, so the decoder waits for room.
    #[test]
    fn the_loop_places_due_audio_when_the_decoder_runs_far_ahead() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut i: i64 = 0;
        let raw_of = |k: i64| 100 * SEC + k * 1_024 * SEC / RATE;
        // Video shows raw 100 s at output 0.
        let a = anchor(1, 0, 100 * SEC);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                anchored_publish_loop(
                    || {
                        // Real AAC block size: 1,024 frames. A 4,800-frame block
                        // lands exactly on the cap and hid the bug this guards.
                        if i >= 1_875 {
                            return Ok(None);
                        }
                        let r = raw_of(i);
                        i += 1;
                        let ms = ms_of(r);
                        let block = AudioBlock::from_interleaved(format, vec![ms; 1_024 * 2])?;
                        Ok(Some((
                            block,
                            multiview_core::time::MediaTime::from_nanos(r),
                        )))
                    },
                    &store,
                    &stop,
                    &|| Some(a),
                    std::time::Duration::from_secs(3),
                    std::time::Duration::from_secs(20),
                    None,
                    "test",
                    false,
                );
            });
            std::thread::sleep(std::time::Duration::from_millis(600));
            let first = raw_at(&store, 0);
            let mid = raw_at(&store, 2 * RATE);
            stop.store(true, Ordering::Release);
            assert_eq!(first, ms_of(raw_of(0)), "the audio due now was evicted");
            assert_eq!(mid, ms_of(raw_of(93)));
        });
    }

    /// The queue is still bounded: pushing past the cap drops the oldest audio
    /// rather than growing (invariant #10). The loop waits for room before it
    /// pushes, so this is only the backstop.
    #[test]
    fn the_decode_queue_is_still_bounded() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let mut q = DecodedQueue::default();
        for i in 0..3_000 {
            let r = 100 * SEC + i * SEC / 10;
            q.push(stamped(format, r), r, 48_000, DECODED_QUEUE_CAP);
        }
        assert!(q.frames <= DECODED_QUEUE_CAP);
        assert!(q.overflow_frames > 0);
    }

    /// Replayed transport timestamps can create overlapping audio spans. The
    /// newest video anchor then belongs to the replay, not to the older queued
    /// blocks. Those blocks must not hold the queue ahead of audible new PCM.
    #[test]
    fn overlapping_replayed_epoch_does_not_starve_fresh_anchored_audio() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut queue = DecodedQueue::default();
        let raw0 = 100 * SEC;
        for i in 0..120 {
            let raw = raw0 + i * SEC / 10;
            queue.push(
                AudioBlock::from_interleaved(format, vec![0.2; 4_800 * 2]).unwrap(),
                raw,
                48_000,
                usize::MAX,
            );
        }
        // Jump back by 12 s, beyond SPLICE_NS, into the old span's raw range.
        queue.push(
            AudioBlock::from_interleaved(format, vec![0.8; 4_800 * 2]).unwrap(),
            raw0,
            48_000,
            usize::MAX,
        );
        let stale_epoch = queue.units.front().unwrap().epoch;
        let replay_epoch = queue.units.back().unwrap().epoch;
        assert_ne!(stale_epoch, replay_epoch);
        assert_eq!(queue.epochs.epoch_of(raw0), Some(replay_epoch));
        let mut placer =
            Placer::new(48_000, 3 * RATE, std::time::Duration::from_secs(1)).require_video_anchor();
        let now = std::time::Instant::now();
        let video = anchor(1, 2 * SEC, raw0);
        assert_eq!(
            placer.map.map(raw0, stale_epoch, &queue.epochs, 0),
            Mapped::None,
            "old epoch has no anchor from the replay"
        );
        placer.step(&store, &mut queue, Some(video), 0, now);
        assert_eq!(placer.stats.skipped, 120 * 4_800);
        assert_eq!(placer.stats.placed, 4_800);
        placer.step(
            &store,
            &mut queue,
            Some(video),
            0,
            now + std::time::Duration::from_secs(30),
        );
        assert!(
            queue.is_empty(),
            "stale head must not block the anchored replay"
        );
        assert_eq!(
            queue.frames, 0,
            "discarded frames are removed from the bound"
        );
        assert_eq!(raw_at(&store, 2 * RATE), 0.8, "only the replay may air");
    }

    /// An older epoch with its own video anchor remains playable even if the
    /// replay has overlapping raw PTS and its own newer video anchor.
    #[test]
    fn overlapping_replay_preserves_playable_older_epoch() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 20 * 48_000);
        let mut queue = DecodedQueue::default();
        let raw0 = 100 * SEC;
        for i in 0..120 {
            let raw = raw0 + i * SEC / 10;
            queue.push(
                AudioBlock::from_interleaved(format, vec![0.2; 4_800 * 2]).unwrap(),
                raw,
                48_000,
                usize::MAX,
            );
        }
        queue.push(
            AudioBlock::from_interleaved(format, vec![0.8; 4_800 * 2]).unwrap(),
            raw0,
            48_000,
            usize::MAX,
        );
        let mut placer = Placer::new(48_000, 16 * RATE, std::time::Duration::from_secs(1))
            .require_video_anchor();
        let old_video = anchor(1, 13 * SEC + 900_000_000, raw0 + 11 * SEC + 900_000_000);
        let replay_video = anchor(2, 3 * SEC, raw0);
        let old_epoch = queue.units.front().unwrap().epoch;
        assert!(placer.map.observe(Some(old_video)));
        assert_eq!(
            placer.map.map(raw0, old_epoch, &queue.epochs, 0),
            Mapped::Video(2 * RATE),
        );
        let now = std::time::Instant::now();
        placer.step(&store, &mut queue, Some(replay_video), 0, now);
        assert!(queue.is_empty());
        assert_eq!(
            placer.stats.skipped, 0,
            "playable old audio is not discarded"
        );
        assert_eq!(raw_at(&store, 2 * RATE), 0.2);
        assert_eq!(raw_at(&store, 3 * RATE), 0.8);
    }

    /// A newer queued epoch alone cannot justify discarding old audio: the
    /// newer epoch must already have a video anchor.
    #[test]
    fn overlapping_replay_without_video_anchor_keeps_old_head() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut queue = DecodedQueue::default();
        let raw0 = 100 * SEC;
        queue.push(stamped(format, raw0), raw0, 48_000, DECODED_QUEUE_CAP);
        queue.push(
            stamped(format, raw0 + 12 * SEC),
            raw0 + 12 * SEC,
            48_000,
            DECODED_QUEUE_CAP,
        );
        queue.push(stamped(format, raw0), raw0, 48_000, DECODED_QUEUE_CAP);
        let mut placer =
            Placer::new(48_000, 3 * RATE, std::time::Duration::from_secs(1)).require_video_anchor();
        let now = std::time::Instant::now();
        placer.step(
            &store,
            &mut queue,
            None,
            0,
            now + std::time::Duration::from_secs(30),
        );
        assert_eq!(queue.units.len(), 3);
        assert_eq!(queue.frames, 3 * 4_800);
        assert_eq!(placer.stats.skipped, 0);
        assert_eq!(store.buffered_frames(), 0);
    }

    #[test]
    fn required_video_anchor_never_self_anchors_after_timeout() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut queue = DecodedQueue::default();
        queue.push(
            AudioBlock::from_interleaved(format, vec![0.6; 1_024 * 2]).expect("audio"),
            100 * SEC,
            48_000,
            DECODED_QUEUE_CAP,
        );
        let mut placer =
            Placer::new(48_000, 48_000, std::time::Duration::from_secs(1)).require_video_anchor();
        let now = std::time::Instant::now();
        placer.step(&store, &mut queue, None, 0, now);
        placer.step(
            &store,
            &mut queue,
            None,
            0,
            now + std::time::Duration::from_secs(30),
        );
        assert_eq!(raw_at(&store, 0), 0.0, "no unlocked audio before B anchor");
        assert_eq!(queue.units.len(), 1, "the block remains held");
    }

    /// No video anchor at all: the audio waits, then stays silent even after
    /// the wait expires; queued blocks can drain without blocking the clock.
    #[test]
    fn audio_without_a_video_anchor_stays_silent_after_the_wait() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut q = DecodedQueue::default();
        for i in 0..20 {
            q.push(
                stamped(format, 7 * SEC + i * SEC / 10),
                7 * SEC + i * SEC / 10,
                48_000,
                usize::MAX,
            );
        }
        let mut placer = Placer::new(48_000, 3 * RATE, std::time::Duration::from_secs(15));
        let t0 = std::time::Instant::now();
        placer.step(&store, &mut q, None, 0, t0);
        assert_eq!(store.buffered_frames(), 0);
        placer.step(
            &store,
            &mut q,
            None,
            0,
            t0 + std::time::Duration::from_secs(16),
        );
        assert_eq!(raw_at(&store, 3 * RATE), 0.0);
        assert_eq!(store.buffered_frames(), 0);
        assert!(q.frames < 20 * 4_800, "expired audio must drain");
    }

    /// Every old unanchored AAC block expires in one pass, not one wait per
    /// block. A new clock span can then lock without an old epoch in front.
    #[test]
    fn queued_unanchored_blocks_expire_together_before_new_anchor() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut q = DecodedQueue::default();
        let old = 100 * SEC;
        for i in 0..900 {
            let raw = old + i * 1_024 * SEC / RATE;
            q.push(stamped(format, raw), raw, 48_000, usize::MAX);
        }
        let now = std::time::Instant::now();
        let mut placer = Placer::new(48_000, 3 * RATE, std::time::Duration::from_secs(15));
        placer.step(&store, &mut q, None, 0, now);
        assert_eq!(q.units.len(), 900);
        let fresh = 200 * SEC;
        q.push(stamped(format, fresh), fresh, 48_000, usize::MAX);
        let fresh_epoch = q.units.back().unwrap().epoch;
        q.units.back_mut().unwrap().enqueued_at = now + std::time::Duration::from_secs(16);
        placer.step(
            &store,
            &mut q,
            None,
            0,
            now + std::time::Duration::from_secs(16),
        );
        assert_eq!(q.units.len(), 1, "all old blocks must expire in one pass");
        assert_eq!(q.units.front().unwrap().epoch, fresh_epoch);
        assert_eq!(store.buffered_frames(), 0, "no unlocked PCM may air");
        let a = anchor(1, 0, fresh);
        placer.step(&store, &mut q, Some(a), 0, now);
        assert!(q.is_empty(), "fresh PCM must not wait behind the old epoch");
        assert_eq!(raw_at(&store, 0), ms_of(fresh));
    }

    /// A stalled decoder discards its backlog and releases the reconnect path
    /// without a per-block anchor wait or an output-clock wait.
    #[test]
    fn stalled_decoder_with_unanchored_backlog_returns_promptly() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut calls = 0;
        let start = std::time::Instant::now();
        anchored_publish_loop(
            || {
                let i = calls;
                calls += 1;
                if i == 600 {
                    return Err(AudioError::Stalled("read timeout".to_owned()));
                }
                let raw = 100 * SEC + i * 1_024 * SEC / RATE;
                let block = AudioBlock::from_interleaved(format, vec![0.5; 2 * 1_024])?;
                Ok(Some((
                    block,
                    multiview_core::time::MediaTime::from_nanos(raw),
                )))
            },
            &store,
            &stop,
            &|| None,
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            false,
        );
        assert_eq!(calls, 601);
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
        assert_eq!(store.buffered_frames(), 0);
    }

    /// The old connection cannot leave an already placed lead in the store
    /// after its decoder fails; a reconnect starts with silence, not old PCM.
    #[test]
    fn stalled_decoder_clears_previously_placed_audio() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let raw = 100 * SEC;
        let mut calls = 0;
        anchored_publish_loop(
            || {
                calls += 1;
                if calls == 1 {
                    let block = AudioBlock::from_interleaved(format, vec![0.5; 2 * 1_024])?;
                    return Ok(Some((
                        block,
                        multiview_core::time::MediaTime::from_nanos(raw),
                    )));
                }
                // Give the placer time to write this block before the stall.
                std::thread::sleep(std::time::Duration::from_millis(120));
                Err(AudioError::Stalled("read timeout".to_owned()))
            },
            &store,
            &stop,
            &|| Some(anchor(1, 0, raw)),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            false,
        );
        assert_eq!(calls, 2);
        assert_eq!(
            store.buffered_frames(),
            0,
            "old PCM must not survive a stall"
        );
    }

    /// A rail whose blocks can never be placed (no usable video anchor, the
    /// production `placed=0, held_steps` wedge) while the source keeps
    /// delivering must end its connection by itself, so the supervisor reopens
    /// it, instead of filling the queue and freezing forever.
    #[test]
    fn a_wedged_rail_ends_its_connection_after_the_held_stall() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut raw = 100 * SEC;
        let start = std::time::Instant::now();
        anchored_publish_loop_with_stall(
            || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                let block = AudioBlock::from_interleaved(format, vec![0.1; 2 * 960])?;
                raw += 20_000_000;
                Ok(Some((
                    block,
                    multiview_core::time::MediaTime::from_nanos(raw),
                )))
            },
            &store,
            &stop,
            &|| Some(anchor(1, 1000 * SEC, 100 * SEC)), // published, but maps this audio far ahead: never placeable
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            true,
            std::time::Duration::from_millis(400),
        );
        assert!(!stop.load(std::sync::atomic::Ordering::Acquire));
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(store.buffered_frames(), 0);
    }

    /// Audio that video maps 40 s ahead of the cursor (beyond the 30 s
    /// placement window, as when the audio rail runs ahead of the picture after
    /// an ad splice) is early, not wedged, while the cursor closes the gap: the
    /// watchdog must not reopen the rail.
    #[test]
    fn audio_ahead_of_the_window_with_an_advancing_cursor_is_not_reopened() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut raw = 100 * SEC;
        let mut cursor = 0_i64;
        let start = std::time::Instant::now();
        anchored_publish_loop_with_stall(
            || {
                if start.elapsed() > std::time::Duration::from_millis(1500) {
                    stop.store(true, std::sync::atomic::Ordering::Release);
                    return Ok(None);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                // The bus advances the cursor 20 ms per 20 ms of wall time.
                cursor += 960;
                store.seek_to(cursor);
                let block = AudioBlock::from_interleaved(format, vec![0.1; 2 * 960])?;
                raw += 20_000_000;
                Ok(Some((
                    block,
                    multiview_core::time::MediaTime::from_nanos(raw),
                )))
            },
            &store,
            &stop,
            &|| Some(anchor(1, 40 * SEC, 100 * SEC)),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            true,
            std::time::Duration::from_millis(400),
        );
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(1500),
            "early audio with a closing cursor must keep waiting"
        );
    }

    /// The same early audio with a FROZEN cursor never arrives: the watchdog
    /// must still reopen the rail (no infinite hold).
    #[test]
    fn audio_ahead_of_the_window_with_a_frozen_cursor_is_reopened() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut raw = 100 * SEC;
        let start = std::time::Instant::now();
        anchored_publish_loop_with_stall(
            || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                let block = AudioBlock::from_interleaved(format, vec![0.1; 2 * 960])?;
                raw += 20_000_000;
                Ok(Some((
                    block,
                    multiview_core::time::MediaTime::from_nanos(raw),
                )))
            },
            &store,
            &stop,
            &|| Some(anchor(1, 40 * SEC, 100 * SEC)),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            true,
            std::time::Duration::from_millis(400),
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
    }

    /// Waiting for the first usable video stamp is not a wedge: no reopen.
    #[test]
    fn waiting_for_a_video_anchor_does_not_trip_the_watchdog() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut raw = 100 * SEC;
        let start = std::time::Instant::now();
        anchored_publish_loop_with_stall(
            || {
                if start.elapsed() > std::time::Duration::from_millis(1500) {
                    stop.store(true, std::sync::atomic::Ordering::Release);
                    return Ok(None);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                let block = AudioBlock::from_interleaved(format, vec![0.1; 2 * 960])?;
                raw += 20_000_000;
                Ok(Some((
                    block,
                    multiview_core::time::MediaTime::from_nanos(raw),
                )))
            },
            &store,
            &stop,
            &|| None,
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            true,
            std::time::Duration::from_millis(400),
        );
        assert!(start.elapsed() >= std::time::Duration::from_millis(1500));
    }

    /// A healthy anchored rail is never reopened by the watchdog.
    #[test]
    fn a_placeable_rail_is_not_reopened_by_the_watchdog() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let raw0 = 100 * SEC;
        let mut n: i64 = 0;
        let start = std::time::Instant::now();
        anchored_publish_loop_with_stall(
            || {
                if start.elapsed() > std::time::Duration::from_millis(1500) {
                    return Ok(None);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                let block = AudioBlock::from_interleaved(format, vec![0.1; 2 * 960])?;
                n += 1;
                Ok(Some((
                    block,
                    multiview_core::time::MediaTime::from_nanos(raw0 + n * 20_000_000),
                )))
            },
            &store,
            &stop,
            &|| Some(anchor(1, 0, raw0)),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            true,
            std::time::Duration::from_millis(400),
        );
        assert!(start.elapsed() >= std::time::Duration::from_millis(1500));
    }

    /// #734, production on 25 December at 21:57: the queue was full of audio from
    /// before the picture moved, so the audio of the new picture was never decoded.
    #[test]
    fn a_full_queue_makes_room_for_the_audio_of_the_picture_that_is_there() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut n: i64 = 0;
        anchored_publish_loop_with_stall(
            || {
                // 3 s of the programme, then 0.5 s of an ad on another clock.
                let (level, raw) = match n {
                    0..=29 => (0.25, 7_000 * SEC + n * SEC / 10),
                    30..=34 => (0.5, 10 * SEC + (n - 30) * SEC / 10),
                    _ => return Ok(None),
                };
                n += 1;
                let block = AudioBlock::from_interleaved(format, vec![level; 9_600])?;
                Ok(Some((
                    block,
                    multiview_core::time::MediaTime::from_nanos(raw),
                )))
            },
            &store,
            &stop,
            &|| Some(anchor(1, 0, 10 * SEC)),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(1),
            None,
            "test",
            true,
            std::time::Duration::from_secs(3),
        );
        assert_eq!(raw_at(&store, 0), 0.5);
    }

    /// Audio is dropped only for a picture whose own audio is not queued. Without a
    /// picture, or when its raw time is queued but not matched yet, a full queue
    /// waits.
    #[test]
    fn a_full_queue_drops_only_for_audio_it_does_not_have() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let mut queue = DecodedQueue::default();
        let block = || AudioBlock::from_interleaved(format, vec![0.5; 9_600]).unwrap();
        queue.push(block(), 7_000 * SEC, 48_000, DECODED_QUEUE_CAP);
        let mut placer =
            Placer::new(48_000, 144_000, std::time::Duration::from_secs(15)).require_video_anchor();
        let now = std::time::Instant::now();
        let mut step = |queue: &mut DecodedQueue, latest| {
            placer.step(&store, queue, latest, 0, now);
            queue.wanted_ns = placer.waiting_picture();
            queue.lacks_wanted()
        };
        assert!(!step(&mut queue, None));
        // A picture 60 s later than its audio is not matched, but that is queued.
        assert!(!step(&mut queue, Some(anchor(1, 60 * SEC, 7_000 * SEC))));
        assert_eq!(queue.wanted_ns, Some(7_000 * SEC));
        // An ad on another clock: its audio is still to come.
        assert!(step(&mut queue, Some(anchor(2, 60 * SEC, 10 * SEC))));
        // The first block that has its raw time ends that, before any placing.
        queue.push(block(), 10 * SEC, 48_000, DECODED_QUEUE_CAP);
        assert!(!queue.lacks_wanted());
    }

    /// A finite stream still drains audio that already has a video mapping.
    #[test]
    fn finite_anchored_stream_drains_before_return() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut sent = false;
        let raw = 100 * SEC;
        anchored_publish_loop(
            || {
                if sent {
                    return Ok(None);
                }
                sent = true;
                let block = AudioBlock::from_interleaved(format, vec![0.5; 2 * 1_024])?;
                Ok(Some((
                    block,
                    multiview_core::time::MediaTime::from_nanos(raw),
                )))
            },
            &store,
            &stop,
            &|| Some(anchor(1, 0, raw)),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            false,
        );
        assert_eq!(raw_at(&store, 0), 0.5);
    }

    /// #734: an input that ended while its audio waits for a picture is opened
    /// again soon, not after the whole [`HELD_STALL`]: the picture that comes is
    /// that of a new connection, and so must the audio be.
    #[test]
    fn an_ended_input_does_not_hold_the_rail_for_audio_without_a_picture() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut blocks = 0;
        let started = std::time::Instant::now();
        anchored_publish_loop(
            || {
                blocks += 1;
                Ok((blocks <= 10).then(|| {
                    (
                        AudioBlock::from_interleaved(format, vec![0.5; 9_600]).unwrap(),
                        multiview_core::time::MediaTime::from_nanos(blocks * 100_000_000),
                    )
                }))
            },
            &store,
            &stop,
            // The picture is still on the clock before the move.
            &|| Some(anchor(1, 0, 7_000_000_000_000)),
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            true,
        );
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_secs(5),
            "held for {took:?}"
        );
    }

    /// A stalled decoder ends the connection instead of retrying 32 read
    /// timeouts.
    #[test]
    fn a_stalled_input_ends_the_connection_on_the_first_error() {
        use std::sync::atomic::AtomicBool;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, 288_000);
        let stop = AtomicBool::new(false);
        let mut calls = 0;
        anchored_publish_loop(
            || {
                calls += 1;
                Err(AudioError::Stalled("read timeout".to_owned()))
            },
            &store,
            &stop,
            &|| None,
            std::time::Duration::from_secs(3),
            std::time::Duration::from_secs(20),
            None,
            "test",
            false,
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_cursor_behind_the_dropped_window_resyncs_to_live_audio() {
        // A live decode bursts 3 s of tone into a 1 s ring while the consumer
        // has not read yet: the first frames are evicted. The consumer's next
        // read must return the live tone, not permanent silence.
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::new(format, 48_000);
        let tone = AudioBlock::from_interleaved(format, vec![0.5f32; 4_800 * 2]).unwrap();
        for _ in 0..30 {
            store.publish(&tone).unwrap();
        }
        let block = store.read(1_600);
        assert!(
            block
                .interleaved()
                .iter()
                .all(|&s| (s - 0.5).abs() < f32::EPSILON),
            "expected live tone after resync, got silence"
        );
        // A cursor far AHEAD of the head (a restarted producer generation)
        // also re-syncs instead of riding silence until the writer catches up.
        store.seek_to(10_000_000);
        let ahead = store.read(1_600);
        assert!(
            ahead
                .interleaved()
                .iter()
                .all(|&s| (s - 0.5).abs() < f32::EPSILON),
            "a cursor far ahead of the head must re-sync to live audio"
        );
        // And the following read continues contiguously (no repeat).
        let next = store.read(1_600);
        assert!(next.interleaved().iter().any(|&s| s != 0.0) || store.buffered_frames() > 0);
    }
}

/// Review R3-04: a `buffered_frames() > threshold` readiness check (the
/// pattern `same_id_file_edit_replaces_audio_worker_and_running_program_store`
/// used before this review) only proves SOME frames arrived — a concurrent,
/// still-publishing producer (the real paced decode loop) can keep writing
/// past that threshold while a test reads a LARGER span right after, landing
/// partway into not-yet-published, silence-filled frames. `measure_pcm`
/// reports exactly this: `Unknown` for a partially covered span, `Measured`
/// only once the WHOLE span is actually published. This is a deterministic,
/// `ffmpeg`-free reproduction of the readiness gap the two named pipeline
/// tests had (they are fixed by waiting on `measure_pcm`/the registry
/// identity directly, not on a partial-arrival threshold).
#[cfg(test)]
mod readiness_threshold_vs_full_coverage_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::format::{AudioFormat, ChannelLayout};
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::sync::Barrier;

    /// A background "decoder" that publishes `total_frames` in `chunks` equal
    /// pieces, pausing `pause` between each — the same shape as the real
    /// paced file decode loop: frames arrive incrementally, not all at once.
    fn spawn_chunked_producer(
        store: Arc<AudioStore>,
        format: AudioFormat,
        total_frames: usize,
        chunks: usize,
        pause: std::time::Duration,
        start: Arc<Barrier>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            start.wait();
            let channels = format.channel_count();
            let per_chunk = total_frames / chunks;
            for _ in 0..chunks {
                let block =
                    AudioBlock::from_interleaved(format, vec![0.5f32; per_chunk * channels])
                        .unwrap();
                store.publish(&block).unwrap();
                std::thread::sleep(pause);
            }
        })
    }

    /// The exact readiness gap: a `buffered_frames() > threshold` check can
    /// pass while the producer is still mid-flight, and a subsequent read of
    /// a LARGER span than what is actually published lands partly in
    /// silence — `measure_pcm` over that same larger span correctly reports
    /// `Unknown` at that moment, not `Measured`.
    #[test]
    fn buffered_frames_threshold_passes_before_a_larger_span_is_fully_published() {
        // 11_520 total frames (the real test's read span) in 6 chunks of
        // 1_920, paced 40ms apart — slow enough that the threshold below
        // (4_800, the real test's old check) is crossed well before the
        // whole 11_520-frame span finishes publishing.
        const TOTAL: usize = 11_520;
        const THRESHOLD: usize = 4_800;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = Arc::new(AudioStore::finite_file(format, 96_000));
        let start = Arc::new(Barrier::new(2));
        let producer = spawn_chunked_producer(
            Arc::clone(&store),
            format,
            TOTAL,
            6,
            std::time::Duration::from_millis(40),
            Arc::clone(&start),
        );
        start.wait();
        // The OLD readiness check: wait only for SOME frames.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while store.buffered_frames() <= THRESHOLD {
            assert!(
                std::time::Instant::now() < deadline,
                "producer made no progress"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // At THIS moment, the full TOTAL-frame span is demonstrably NOT yet
        // fully published — proving the old check's threshold is not a proxy
        // for "the span I am about to read is fully there".
        assert!(
            matches!(store.measure_pcm(0, TOTAL), PcmMeasurement::Unknown),
            "the old threshold check must NOT already guarantee full coverage \
             of the larger span a subsequent read would consume"
        );
        producer.join().unwrap();
        // Once the producer finishes, the same span IS fully covered — this
        // is the condition the fixed pipeline tests wait on instead.
        assert!(matches!(
            store.measure_pcm(0, TOTAL),
            PcmMeasurement::Measured { .. }
        ));
    }

    /// The fixed pattern: waiting on `measure_pcm` for the EXACT span never
    /// observes a partial span as ready, however the producer paces its
    /// chunks, and always exactly matches "fully published".
    #[test]
    fn waiting_on_measure_pcm_never_observes_a_partial_span_as_ready() {
        const TOTAL: usize = 11_520;
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = Arc::new(AudioStore::finite_file(format, 96_000));
        let seen_partial = Arc::new(AtomicBool::new(false));
        // 3 waiters: this thread, the producer thread, and the checker thread.
        let start = Arc::new(Barrier::new(3));
        let producer = spawn_chunked_producer(
            Arc::clone(&store),
            format,
            TOTAL,
            6,
            std::time::Duration::from_millis(10),
            Arc::clone(&start),
        );
        let checker_store = Arc::clone(&store);
        let checker_seen_partial = Arc::clone(&seen_partial);
        let checker_start = Arc::clone(&start);
        let checker = std::thread::spawn(move || {
            checker_start.wait();
            loop {
                match checker_store.measure_pcm(0, TOTAL) {
                    PcmMeasurement::Measured { .. } => break,
                    PcmMeasurement::Unknown => {
                        if checker_store.buffered_frames() > 0
                            && checker_store.buffered_frames() < TOTAL
                        {
                            checker_seen_partial.store(true, AtomicOrdering::Relaxed);
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        start.wait();
        producer.join().unwrap();
        checker.join().unwrap();
        // The checker DID observe partial buffering (proving the race window
        // is real, not merely instantaneous) yet never treated it as ready —
        // `measure_pcm` only returned `Measured` once the whole span landed.
        assert!(
            seen_partial.load(AtomicOrdering::Relaxed),
            "the test setup must actually exercise the partial-buffering window"
        );
        assert!(matches!(
            store.measure_pcm(0, TOTAL),
            PcmMeasurement::Measured { .. }
        ));
    }
}

#[cfg(test)]
mod timeline_capacity_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::format::{AudioFormat, ChannelLayout};

    /// A live HLS source delivers a whole segment at once, so its audio is
    /// placed up to (lead + one segment) ahead of the bus cursor. msnow's
    /// segments are 9.2 s: the first block of a burst lands ~9.5 s ahead. The
    /// timeline store must keep everything placed until the cursor reads it;
    /// evicting it plays as silence (seen on air: msnow mostly silent,
    /// cnn-usa brief dropouts at 5.6 s segments + 2 s lead).
    #[test]
    fn audio_placed_a_whole_long_segment_ahead_is_played_not_evicted() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::timeline(format, TIMELINE_CAPACITY);
        let rate = 48_000_i64;
        // Place 9.5 s of tone starting at the cursor (0), in 100 ms blocks,
        // all before the bus reads anything.
        let block_frames = 4_800_usize;
        let tone = AudioBlock::from_interleaved(format, vec![0.5_f32; block_frames * 2]).unwrap();
        let blocks = (95 * rate / 10) / i64::try_from(block_frames).unwrap();
        for i in 0..blocks {
            store
                .publish_at(i * i64::try_from(block_frames).unwrap(), &tone)
                .unwrap();
        }
        // The bus now reads from the start, one 1600-frame tick at a time.
        store.seek_to(0);
        let ticks = usize::try_from(blocks).unwrap() * block_frames / 1_600;
        let mut silent = 0;
        for _ in 0..ticks {
            if store.read(1_600).interleaved().iter().all(|&v| v == 0.0) {
                silent += 1;
            }
        }
        assert_eq!(
            silent, 0,
            "{silent}/{ticks} ticks of placed audio were evicted before playout"
        );
    }
}
