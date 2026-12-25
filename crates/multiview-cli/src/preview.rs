//! The engine-backed live-preview provider for the control plane.
//!
//! Implements [`multiview_control::PreviewProvider`] by sampling, isolation-safe
//! (invariant #10):
//! * the **program** — a wait-free latest-frame slot ([`ProgramSlot`]) the engine
//!   loop publishes a throttled clone of the composited canvas into; and
//! * each **input** — the lock-free per-source
//!   [`TileStore`](multiview_framestore::TileStore), read at the current
//!   wall-clock instant.
//!
//! NV12→JPEG encoding (via [`multiview_preview::Nv12JpegEncoder`]) runs on the
//! request task, never on the output-clock loop. No path here blocks the engine.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use multiview_audio::format::AudioBlock;
use multiview_compositor::pipeline::Nv12Image;
use multiview_control::PreviewProvider;
use multiview_core::time::MediaTime;
use multiview_engine::{MonotonicTimeSource, TimeSource};
use multiview_preview::{JpegEncoder, Nv12JpegEncoder};

use crate::live_sources::SharedStores;

/// The wait-free slot the engine loop publishes the latest composited program
/// frame into (throttled to the preview rate). Cloned into both the engine
/// (writer) and the provider (reader); neither blocks the other.
pub type ProgramSlot = Arc<multiview_framestore::SwapCell<Option<Arc<Nv12Image>>>>;

/// The wait-free slot the monitor-wall worker (ADR-0103) publishes its current
/// geometry into; `None` while the wall is off, starting, or failed.
pub type WallSlot =
    Arc<multiview_framestore::SwapCell<Option<Arc<multiview_control::preview::WallGeometry>>>>;

/// One composed wall picture and the layout generation of its source cells.
#[derive(Debug)]
pub struct WallPicture {
    /// Changes whenever the wall cells change; an old WHEP focus must not see new pixels.
    pub generation: u64,
    /// The encoded worker's newest composed picture.
    pub image: Arc<Nv12Image>,
}

/// Wait-free latest composed wall picture, never the Program picture.
pub type WallPictureSlot = Arc<multiview_framestore::SwapCell<Option<Arc<WallPicture>>>>;

/// Shared newest composed wall picture; read without a lock by WHEP encoders.
#[must_use]
pub fn wall_picture_slot() -> WallPictureSlot {
    Arc::new(multiview_framestore::SwapCell::empty())
}

/// Create an empty wall-geometry slot.
#[must_use]
pub fn wall_slot() -> WallSlot {
    Arc::new(multiview_framestore::SwapCell::empty())
}

/// Create an empty program slot (no frame published yet).
#[must_use]
pub fn program_slot() -> ProgramSlot {
    Arc::new(multiview_framestore::SwapCell::empty())
}

/// The ring depth of the program-audio preview slot — a handful of blocks
/// (ADR-P001 shallow preview ring). At a ~25–50 Hz tick that is well under a
/// second of audio: enough that a WHEP driver pumping at its 20 ms cadence never
/// misses a block between samples, shallow enough that a stalled consumer holds
/// only a trivial bounded buffer.
const PROGRAM_AUDIO_RING: usize = 8;

/// A bounded, **drop-oldest** preview tap of the **post-loudnorm program PCM**
/// (ADR-P006 audio): the bake consumer pushes each emitted [`AudioBlock`] (the
/// exact block the stream encodes + the display heads hear) and the WHEP egress
/// provider drains it, Opus-encodes, and feeds the peer.
///
/// ## Isolation (invariant #1 / #10)
///
/// This is a preview tap, **never** on the engine hot loop: the bake consumer
/// pushes off the output-clock thread, and a slow or absent WHEP consumer only
/// loses the oldest blocks — the push is wait-free-bounded and **can never
/// back-pressure** the consumer, the encode, or the engine. Cloneable (an `Arc`
/// over the ring); the producer and consumer hold short, non-overlapping critical
/// sections.
#[derive(Clone, Debug, Default)]
pub struct ProgramAudioSlot {
    ring: Arc<Mutex<VecDeque<AudioBlock>>>,
}

impl ProgramAudioSlot {
    /// A fresh empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self {
            ring: Arc::new(Mutex::new(VecDeque::with_capacity(PROGRAM_AUDIO_RING))),
        }
    }

    /// Push one emitted program block, evicting the oldest if the ring is full
    /// (drop-oldest). Non-blocking; a poisoned lock is a no-op (the tap is
    /// best-effort — losing a preview block never affects the program). Returns
    /// `true` if a block was evicted (the consumer is behind) — a "the consumer is
    /// falling behind" signal a caller that does not care can bind to `_`.
    #[must_use]
    pub fn push(&self, block: AudioBlock) -> bool {
        let Ok(mut ring) = self.ring.lock() else {
            return false;
        };
        let mut evicted = false;
        while ring.len() >= PROGRAM_AUDIO_RING {
            ring.pop_front();
            evicted = true;
        }
        ring.push_back(block);
        evicted
    }

    /// Pop the oldest queued block, or `None` if the slot is empty. Non-blocking;
    /// draining slowly only drops the oldest at the producer — never back-pressures
    /// it (invariant #10).
    #[must_use]
    pub fn pop(&self) -> Option<AudioBlock> {
        self.ring.lock().ok().and_then(|mut r| r.pop_front())
    }

    /// The number of blocks currently queued (tests / telemetry).
    #[must_use]
    pub fn len(&self) -> usize {
        self.ring.lock().map_or(0, |r| r.len())
    }

    /// Whether the slot is currently empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `other` is this very ring (a clone of the same slot).
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.ring, &other.ring)
    }
}

/// The run's mix-minus return taps (#1070) for the WHEP fallback: one bounded
/// drop-oldest [`ProgramAudioSlot`] per distinct exclusion set, and which
/// configured output reads which. The bake consumer pushes each return's
/// post-loudnorm block into its slot exactly as it pushes the program into
/// the program tap; the WHEP provider encodes each slot once (lazily, only
/// while a peer listens) and gives an `Output(id)` session its output's
/// return instead of the program. Empty (the default) = no return declared:
/// nothing is pushed or drained. Cloneable; every clone is the same registry.
#[derive(Clone, Debug, Default)]
pub struct ReturnAudioTaps {
    current: Arc<Mutex<Arc<ReturnTapTable>>>,
}

#[derive(Debug, Default)]
struct ReturnTapTable {
    /// One slot per return, in the run's return order.
    slots: Vec<ProgramAudioSlot>,
    /// Configured output id -> index into `slots`.
    outputs: std::collections::HashMap<String, usize>,
}

impl ReturnAudioTaps {
    /// Publish a run's returns: `count` fresh slots, and each output's index.
    /// Returns the slots in return order (the consumer's push targets). A
    /// previous run's slots are released; a session already holding one
    /// simply stops receiving audio.
    #[must_use]
    pub fn publish(
        &self,
        count: usize,
        outputs: impl IntoIterator<Item = (String, usize)>,
    ) -> Vec<ProgramAudioSlot> {
        let slots: Vec<ProgramAudioSlot> = (0..count).map(|_| ProgramAudioSlot::new()).collect();
        let table = ReturnTapTable {
            slots: slots.clone(),
            outputs: outputs.into_iter().filter(|(_, i)| *i < count).collect(),
        };
        if let Ok(mut current) = self.current.lock() {
            *current = Arc::new(table);
        }
        slots
    }

    fn table(&self) -> Arc<ReturnTapTable> {
        self.current
            .lock()
            .map_or_else(|_| Arc::default(), |table| Arc::clone(&table))
    }

    /// The return slot output `id` carries, if it declares one.
    #[must_use]
    pub fn for_output(&self, id: &str) -> Option<ProgramAudioSlot> {
        let table = self.table();
        table
            .outputs
            .get(id)
            .and_then(|&index| table.slots.get(index))
            .cloned()
    }

    /// Every current return slot, in return order.
    #[must_use]
    pub fn slots(&self) -> Vec<ProgramAudioSlot> {
        self.table().slots.clone()
    }
}

/// Engine-backed [`PreviewProvider`]: encodes the latest program + per-input
/// frames to JPEG on demand.
pub struct CliPreviewProvider {
    program: ProgramSlot,
    switcher_preview: Option<ProgramSlot>,
    /// The **live-updatable** per-input store map (ADR-W018): the run seeds it
    /// with the startup sources and the live-source hub RCUs additions/removals
    /// in, so live-added inputs are previewable. Reads are wait-free snapshots.
    stores: SharedStores,
    encoder: Nv12JpegEncoder,
    clock: MonotonicTimeSource,
    emitted: Option<Box<dyn Fn() -> Option<MediaTime> + Send + Sync>>,
    wall: Option<WallSlot>,
    /// Keeps the wall worker running for the control plane's lifetime.
    #[allow(dead_code)] // Owned only to keep the wall worker alive.
    wall_owner: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl CliPreviewProvider {
    /// Build a provider reading the program `slot` and the shared per-input
    /// `stores` map (see [`crate::live_sources::shared_stores`]).
    #[must_use]
    pub fn new(program: ProgramSlot, stores: SharedStores) -> Self {
        Self {
            program,
            switcher_preview: None,
            stores,
            encoder: Nv12JpegEncoder::new(),
            clock: MonotonicTimeSource::new(),
            emitted: None,
            wall: None,
            wall_owner: None,
        }
    }

    /// Serve the monitor-wall geometry from `slot`, keeping `owner` (the wall
    /// worker handle) alive as long as this provider.
    #[must_use]
    pub fn with_wall(
        mut self,
        slot: WallSlot,
        owner: Box<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        self.wall = Some(slot);
        self.wall_owner = Some(owner);
        self
    }

    /// The shared per-source store map this provider reads.
    #[must_use]
    pub fn stores(&self) -> SharedStores {
        Arc::clone(&self.stores)
    }

    /// The control snapshot is written after composition. Only this output
    /// timestamp may release obsolete history on a preview-only input.
    #[must_use]
    pub fn with_emitted_clock(
        mut self,
        clock: impl Fn() -> Option<i64> + Send + Sync + 'static,
    ) -> Self {
        self.emitted = Some(Box::new(move || clock().map(MediaTime::from_nanos)));
        self
    }

    fn emitted_pts(&self) -> Option<MediaTime> {
        self.emitted.as_ref().and_then(|clock| clock())
    }

    /// Attach a genuinely separate preview bus tap; no tap means PVW is
    /// unavailable rather than a deceptive copy of Program.
    #[must_use]
    pub fn with_switcher_preview(mut self, slot: ProgramSlot) -> Self {
        self.switcher_preview = Some(slot);
        self
    }

    /// Encode one NV12 image to a JPEG, packing the Y and interleaved Cb/Cr
    /// planes into the contiguous NV12 buffer the encoder expects.
    fn encode(&self, image: &Nv12Image, quality: u8) -> Option<Vec<u8>> {
        let y = image.y_plane();
        let uv = image.uv_plane();
        let mut plane = Vec::with_capacity(y.len().saturating_add(uv.len()));
        plane.extend_from_slice(y);
        plane.extend_from_slice(uv);
        self.encoder
            .encode_nv12(&plane, image.width(), image.height(), quality)
            .ok()
    }
}

impl PreviewProvider for CliPreviewProvider {
    fn program_jpeg(&self, quality: u8) -> Option<Vec<u8>> {
        let frame = self.program.load()?;
        self.encode(&frame, quality)
    }

    fn switcher_preview_jpeg(&self, quality: u8) -> Option<Vec<u8>> {
        let frame = self.switcher_preview.as_ref()?.load()?;
        self.encode(&frame, quality)
    }

    fn input_jpeg(&self, id: &str, quality: u8) -> Option<Vec<u8>> {
        let stores = self.stores.load();
        let store = stores.get(id)?;
        let frame = if let Some(pts) = self.emitted_pts() {
            Arc::clone(store.read_at(pts).frame()?)
        } else {
            store.peek_picture(MediaTime::from_nanos(self.clock.now_nanos()))?
        };
        self.encode(&frame, quality)
    }

    fn input_sample(&self, id: &str, quality: u8) -> Option<(Vec<u8>, Option<i64>)> {
        let stores = self.stores.load();
        let store = stores.get(id)?;
        let (frame, stamp) = store.latest_preview(self.emitted_pts())?;
        Some((
            self.encode(&frame, quality)?,
            stamp.map(MediaTime::as_nanos),
        ))
    }

    fn vision_picture(&self, id: &str) -> Option<(Vec<u8>, i64, Option<u64>)> {
        let (frame, pts, generation) = self
            .stores
            .load()
            .get(id)?
            .vision_picture(self.emitted_pts())?;
        Some((self.encode(&frame, 85)?, pts.as_nanos(), generation))
    }

    fn wall(&self) -> Option<multiview_control::preview::WallGeometry> {
        self.wall
            .as_ref()?
            .load()
            .map(|geometry| (*geometry).clone())
    }

    fn input_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.stores.load().keys().cloned().collect();
        ids.sort();
        ids
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;
    use multiview_audio::format::{AudioFormat, ChannelLayout};
    use multiview_core::color::ColorInfo;

    fn color() -> ColorInfo {
        ColorInfo::default().resolve_defaults(64, 64)
    }

    fn block(format: AudioFormat, value: f32, frames: usize) -> AudioBlock {
        AudioBlock::from_interleaved(format, vec![value; frames * format.channel_count()]).unwrap()
    }

    #[test]
    fn program_audio_slot_delivers_blocks_fifo_then_empties() {
        let fmt = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let slot = ProgramAudioSlot::new();
        assert!(slot.is_empty());
        assert!(slot.pop().is_none(), "empty slot yields None");

        // Exactly-representable f32 sentinels so the FIFO-order assertion is a
        // bit-exact comparison (no float-equality lint trip).
        let (first, second) = (0.25_f32, 0.5_f32);
        assert!(
            !slot.push(block(fmt, first, 960)),
            "first push evicts nothing"
        );
        assert!(!slot.push(block(fmt, second, 960)));
        assert_eq!(slot.len(), 2);
        // FIFO order: oldest out first (bit-exact for the exact sentinels).
        assert_eq!(
            slot.pop().unwrap().interleaved()[0].to_bits(),
            first.to_bits()
        );
        assert_eq!(
            slot.pop().unwrap().interleaved()[0].to_bits(),
            second.to_bits()
        );
        assert!(slot.is_empty());
    }

    #[test]
    fn program_audio_slot_is_bounded_drop_oldest_under_a_stalled_consumer() {
        // INVARIANT #10: a stalled WHEP consumer (never popping) must NEVER let the
        // tap grow or back-pressure the producer. Pushing far more blocks than the
        // ring depth stays bounded and drops the oldest — wait-free, never queued.
        let fmt = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let slot = ProgramAudioSlot::new();
        let started = std::time::Instant::now();
        let mut evicted_any = false;
        for _ in 0..10_000u32 {
            if slot.push(block(fmt, 0.25, 480)) {
                evicted_any = true;
            }
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "pushing into a drop-oldest slot never blocks on a stalled consumer"
        );
        assert!(evicted_any, "a full ring evicts the oldest");
        assert!(
            slot.len() <= PROGRAM_AUDIO_RING,
            "the ring stays bounded (never grows): len {} <= {}",
            slot.len(),
            PROGRAM_AUDIO_RING
        );
    }

    #[test]
    fn program_jpeg_encodes_the_published_frame_and_none_when_empty() {
        let slot = program_slot();
        let provider = CliPreviewProvider::new(
            Arc::clone(&slot),
            crate::live_sources::shared_stores(std::collections::HashMap::new()),
        );
        // Empty slot -> no still.
        assert!(provider.program_jpeg(70).is_none());

        // Publish a solid frame; the provider returns a valid JPEG (SOI marker).
        let frame = Nv12Image::solid(64, 64, 120, 128, 128, color()).unwrap();
        slot.store(Some(Arc::new(frame)));
        let jpeg = provider.program_jpeg(70).expect("a still is produced");
        assert!(
            jpeg.len() > 2 && jpeg[0] == 0xFF && jpeg[1] == 0xD8,
            "JPEG SOI marker"
        );
    }

    #[test]
    fn observation_prunes_at_emitted_time_not_the_latest_picture() {
        let store = Arc::new(multiview_framestore::TileStore::with_defaults("feed"));
        let stores = std::collections::HashMap::from([("feed".to_owned(), Arc::clone(&store))]);
        let provider =
            CliPreviewProvider::new(program_slot(), crate::live_sources::shared_stores(stores))
                .with_emitted_clock(|| Some(20));
        // Fresh producer pictures, not heartbeats that reuse a held frame.
        for n in [10, 20, 30] {
            store.publish(
                Nv12Image::solid(64, 64, 120, 128, 128, color()).unwrap(),
                MediaTime::from_nanos(n),
            );
        }
        let (_, stamp) = provider.input_sample("feed", 70).unwrap();
        assert_eq!(stamp, Some(30));
        store.publish(
            Nv12Image::solid(64, 64, 120, 128, 128, color()).unwrap(),
            MediaTime::from_nanos(40),
        );
        assert_eq!(store.retained_frames(), 3, "preserve 20 and 30, release 10");
    }

    #[test]
    fn restamped_hold_is_not_evidence_even_after_ring_pruning() {
        let store = Arc::new(multiview_framestore::TileStore::with_defaults("feed"));
        let stores = std::collections::HashMap::from([("feed".to_owned(), Arc::clone(&store))]);
        let provider =
            CliPreviewProvider::new(program_slot(), crate::live_sources::shared_stores(stores))
                .with_emitted_clock(|| Some(i64::MAX));
        let frame = Arc::new(Nv12Image::solid(64, 64, 120, 128, 128, color()).unwrap());
        store.publish_arc(Arc::clone(&frame), MediaTime::ZERO);
        assert_eq!(provider.input_sample("feed", 70).unwrap().1, Some(0));
        for n in 1..=300 {
            store.publish_arc(Arc::clone(&frame), MediaTime::from_nanos(n));
            assert_eq!(provider.input_sample("feed", 70).unwrap().1, None);
        }
        assert!(store.retained_frames() <= 2);
        store.publish(
            Nv12Image::solid(64, 64, 120, 128, 128, color()).unwrap(),
            MediaTime::from_nanos(301),
        );
        assert_eq!(provider.input_sample("feed", 70).unwrap().1, Some(301));
        drop(frame);
        store.clear();
        assert!(provider.input_sample("feed", 70).is_none());
    }

    #[test]
    fn input_ids_are_sorted_and_unknown_input_is_none() {
        let mut stores = std::collections::HashMap::new();
        for id in ["zeta", "alpha"] {
            stores.insert(
                id.to_owned(),
                Arc::new(multiview_framestore::TileStore::<Nv12Image>::with_defaults(
                    id,
                )),
            );
        }
        let provider =
            CliPreviewProvider::new(program_slot(), crate::live_sources::shared_stores(stores));
        assert_eq!(
            provider.input_ids(),
            vec!["alpha".to_owned(), "zeta".to_owned()]
        );
        // A known-but-empty store yields no still; an unknown id likewise.
        assert!(provider.input_jpeg("alpha", 70).is_none());
        assert!(provider.input_jpeg("nope", 70).is_none());
    }
}
