//! Effective-output subscriptions over already-encoded whole AV windows.
//!
//! The dispatcher is the sole queue owner. Control-plane subscribe/revoke
//! commands cross a bounded channel; production never locks or waits for a peer.
//! A slow subscriber loses its own entire window without affecting another
//! subscriber or a physical SRT/HLS binding. Codec metadata is supplied from
//! opened encoders, never inferred from desired output configuration.
//!
//! Every subscription retains the *actual* transport ownership: the window it
//! receives is an [`Arc<BatchLease>`] over its own bounded queue, whose packets
//! are `av_packet_ref` copies that share one coded payload allocation with the
//! encoder emission. Cloning a window for a converter adds references, never
//! media, and the last drop releases the referenced bytes.
//!
//! Cancellation has exactly one writer on each side. This registry owns
//! [`SubscriptionRevokeHandle`]; the external transport owns its own fence. Each
//! side observes the other's monotonic flag read-only — writing the peer's flag
//! would strand that fence's own waiters, so no code here ever stores into the
//! external token.
#![allow(dead_code)] // reason: published registry + tap seam; the reviewed wiring is the single `WindowDelivery` wrap at the egress construction point (output-owner change in this series).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;
use multiview_audio::format::AudioFormat;
use multiview_control::WhepScope;
use multiview_core::time::Rational;
use multiview_ffmpeg::{CodecKind, EncodedPacket, NalFraming, StreamCodecParameters, StreamKind};
use multiview_framestore::SwapCell;
use multiview_output::batch::{BatchLease, BoundedBatchQueue, OfferError, RecoveryGate};

use crate::binding_delivery::WindowDelivery;

/// Maximum independent subscriptions to one producer. No thread per peer.
const MAX_PEERS: usize = 16;
/// Command depth limits unprocessed attach requests from the control plane.
const COMMAND_DEPTH: usize = 32;
const OPTIONAL_INGRESS_DEPTH: usize = 8;
/// Whole admitted leases awaiting the transport (each retains its reservation).
const WINDOW_HANDOFF: usize = 2;

/// Opened video codec data for an effective rendition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VideoDescriptor {
    /// Converter-facing RFC 6381 token from actual SPS bytes. A libav identity
    /// is internal-only while the initial metadata remains unavailable.
    pub(crate) codec: String,
    /// Exact opened libav codec identity — never a requested token or a guessed
    /// profile.
    pub(crate) codec_id: String,
    pub(crate) coded_width: u32,
    pub(crate) coded_height: u32,
    /// Validated decoder description, possibly derived from emitted parameter
    /// sets. This does NOT change packet framing: avcC samples need conversion.
    pub(crate) config: Option<Vec<u8>>,
    pub(crate) time_base: Rational,
    /// Actual output clock cadence, independent of the packet timestamp scale.
    pub(crate) cadence: Rational,
    /// Opened codec bitrate; unknown stays absent.
    pub(crate) bitrate_bps: Option<u64>,
    /// Recovery policy proven from the opened codec record. `None` means this
    /// codec has no verifiable random-access point, so the queue fails closed
    /// after a loss instead of trusting a KEY flag.
    pub(crate) recovery: Option<RecoveryGate>,
    /// Coded framing the packets of this rendition use.
    pub(crate) framing: NalFraming,
    /// Opened encoder's verified no-reorder proof. `MoQ` PTS-only mapping
    /// rejects `Unknown`; this is not a planned codec-option guess.
    pub(crate) reorder: crate::rendition_workers::ReorderBound,
}
impl VideoDescriptor {
    /// Descriptor from the **opened** encoder snapshot. The recovery gate is
    /// derived from the opened codec configuration record, never from the
    /// configured codec name, and is `None` when no framing proof exists.
    pub(crate) fn from_opened(
        params: &StreamCodecParameters,
        time_base: Rational,
        reorder: crate::rendition_workers::ReorderBound,
        cadence: Rational,
    ) -> Option<Self> {
        let (coded_width, coded_height) = params.video_dimensions()?;
        let framing = params.nal_framing();
        let recovery = match (params.codec_id(), framing) {
            (ffmpeg::codec::Id::H264, Some(framing)) => Some(RecoveryGate::StrictRap {
                codec: CodecKind::H264,
                framing,
            }),
            (ffmpeg::codec::Id::HEVC, Some(framing)) => Some(RecoveryGate::StrictRap {
                codec: CodecKind::Hevc,
                framing,
            }),
            _ => None,
        };
        let identity = format!("{:?}", params.codec_id());
        let extradata = params.codec_config_bytes();
        let record = match params.codec_id() {
            ffmpeg::codec::Id::H264 => extradata
                .as_deref()
                .and_then(multiview_ffmpeg::codec_metadata::AvcDecoderConfig::from_extradata)
                .map(|config| (config.codec, config.description)),
            ffmpeg::codec::Id::HEVC => extradata
                .as_deref()
                .and_then(multiview_ffmpeg::codec_metadata::HevcDecoderConfig::from_extradata)
                .map(|config| (config.codec, config.description)),
            _ => None,
        };
        let (codec, config) = match record {
            Some((codec, description)) => (codec, Some(description)),
            // Internal pending markers ("H264"/"HEVC"): never published; the
            // tap fills the record from the first emitted random-access point.
            None if matches!(
                params.codec_id(),
                ffmpeg::codec::Id::H264 | ffmpeg::codec::Id::HEVC
            ) =>
            {
                (identity.clone(), None)
            }
            None => (
                params
                    .hls_codec()
                    .map_or_else(|| identity.clone(), str::to_owned),
                None,
            ),
        };
        Some(Self {
            codec,
            codec_id: identity,
            coded_width,
            coded_height,
            config,
            time_base,
            cadence,
            bitrate_bps: params.opened_bit_rate(),
            recovery,
            // Codecs with no NAL record emit their raw elementary stream; that is
            // the Annex-B framing the encoders produce, not a guess about a RAP.
            framing: framing.unwrap_or(NalFraming::AnnexB),
            reorder,
        })
    }
}
/// Opened audio stream data in stable stream order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioDescriptor {
    pub(crate) track: String,
    pub(crate) kind: StreamKind,
    pub(crate) codec: String,
    /// Actual opened bitrate. Unknown remains absent; admission must fail closed.
    pub(crate) bitrate_bps: Option<u64>,
    pub(crate) sample_rate: u32,
    pub(crate) channels: u32,
    pub(crate) config: Option<Vec<u8>>,
    pub(crate) time_base: Rational,
    /// ISO-639 language of the output's audio slot for this stream, if any.
    pub(crate) language: Option<String>,
    /// The output's menu label for this stream (slot name, else route title).
    pub(crate) title: Option<String>,
    /// Whether THIS output carries the stream (its windows contain it). The
    /// descriptor list names every opened stream; a cast output's selection
    /// may carry fewer.
    pub(crate) carried: bool,
}

/// Per-output metadata of one carried audio stream (see [`OpenedRenditions`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AudioMeta {
    /// Stream slot: 0 is the program mix, track `i` is `i + 1`.
    pub(crate) slot: usize,
    pub(crate) language: Option<String>,
    pub(crate) title: Option<String>,
}
impl AudioDescriptor {
    /// Descriptor from the **opened** audio encoder snapshot plus the running
    /// program-bus format the encoder is fed from — never a requested config
    /// value.
    pub(crate) fn from_opened(
        track: &str,
        kind: StreamKind,
        params: &StreamCodecParameters,
        time_base: Rational,
        bus: AudioFormat,
    ) -> Self {
        Self {
            track: track.to_owned(),
            kind,
            codec: params
                .hls_codec()
                .map_or_else(|| format!("{:?}", params.codec_id()), str::to_owned),
            bitrate_bps: params.opened_bit_rate(),
            sample_rate: bus.sample_rate(),
            channels: u32::try_from(bus.channel_count()).unwrap_or(0),
            config: params.codec_config_bytes(),
            time_base,
            language: None,
            title: None,
            carried: true,
        }
    }
}
/// Resource identity that an external authorization provider must verify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DependencyKind {
    Source,
    Output,
    Program,
    MixEffect,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dependency {
    pub(crate) kind: DependencyKind,
    pub(crate) id: String,
}
/// Immutable effective binding snapshot; no pending desired fields are present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveBinding {
    pub(crate) program_id: String,
    pub(crate) bus_id: String,
    pub(crate) output_id: String,
    pub(crate) output_index: usize,
    pub(crate) config_generation: u64,
    pub(crate) video: VideoDescriptor,
    pub(crate) audio: Vec<AudioDescriptor>,
    pub(crate) dependencies: Vec<Dependency>,
}
impl EffectiveBinding {
    /// Actual managed source IDs referenced by this effective output. Program,
    /// output and mix/effect dependencies remain separately typed for auth.
    pub(crate) fn source_dependencies(&self) -> impl Iterator<Item = &str> {
        self.dependencies
            .iter()
            .filter(|d| d.kind == DependencyKind::Source)
            .map(|d| d.id.as_str())
    }
    /// The opened descriptor selected for one encoder stream kind, if any.
    pub(crate) fn audio_for(&self, kind: StreamKind) -> Option<&AudioDescriptor> {
        self.audio.iter().find(|audio| audio.kind == kind)
    }
}

/// A typed refusal instead of an implicit new encode or a guessed scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubscribeError {
    /// The scope names a resource whose rendition is not admitted right now.
    Unavailable,
    /// Program and input previews have no independent encoded key in this
    /// registry; refusing is the documented alternative to a hidden encoder.
    UnsupportedScope,
    /// The caller resolved a different configuration generation.
    StaleGeneration,
    /// The per-producer peer cap or the attach command depth is exhausted.
    Capacity,
    /// The producer ended; no further window can arrive.
    ProducerEnded,
    /// `av_packet_ref` failed while copying a window for a transport.
    PacketReference,
}
/// One whole lease with the effective output configuration generation.
pub(crate) struct SubscriptionWindow {
    pub(crate) permit: Arc<BatchLease>,
    pub(crate) config_generation: u64,
    /// Producer-measured collection span of this window (≤ 250 ms).
    pub(crate) media_span: Duration,
}
impl SubscriptionWindow {
    /// Copy the whole admitted window into independently writable transport
    /// packets that all retain one shared permit. All-or-nothing: a failed
    /// reference releases the partial copy, never a truncated AV window.
    ///
    /// # Errors
    /// [`SubscribeError::PacketReference`] if any `av_packet_ref` fails.
    pub(crate) fn clone_window(&self) -> Result<Vec<EncodedPacket>, SubscribeError> {
        let packets = self.permit.packets();
        let mut owned = Vec::with_capacity(packets.len());
        for packet in packets {
            owned.push(
                packet
                    .clone_shared_ref()
                    .map_err(|_| SubscribeError::PacketReference)?,
            );
        }
        Ok(owned)
    }
}

/// Read-only observation of the external transport's own cancellation identity.
///
/// The transport publishes revocation through its own fence (which also wakes
/// its waiters). This registry never writes the flag: a bare store would leave
/// those waiters asleep and turn a fence into a silent, half-revoked state.
#[derive(Clone)]
pub(crate) struct ExternalCancellation {
    cancelled: Arc<AtomicBool>,
}
impl ExternalCancellation {
    /// Observe a flag the transport owns and publishes. Never written here.
    pub(crate) fn observe(cancelled: Arc<AtomicBool>) -> Self {
        Self { cancelled }
    }
    /// Monotonic: once the transport has revoked, this stays true.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// Cloneable synchronous revoke fence suitable for an external Send+Sync
/// demand guard, without sharing the single-consumer packet receiver.
///
/// `revoke` writes only this registry's own flag (and releases the peer slot
/// exactly once). The external token is a read-only input, so the transport's
/// own cancellation path stays the sole writer of its own fence.
#[derive(Clone)]
pub(crate) struct SubscriptionRevokeHandle {
    own_revoked: Arc<AtomicBool>,
    external: ExternalCancellation,
    released: Arc<AtomicBool>,
    slots: Arc<AtomicUsize>,
}
impl SubscriptionRevokeHandle {
    pub(crate) fn revoke(&self) {
        self.own_revoked.store(true, Ordering::Release);
        if !self.released.swap(true, Ordering::AcqRel) {
            self.slots.fetch_sub(1, Ordering::AcqRel);
        }
    }
    pub(crate) fn is_revoked(&self) -> bool {
        self.own_revoked.load(Ordering::Acquire) || self.external.is_cancelled()
    }
    /// True once this registry stopped its own producer for this subscription.
    pub(crate) fn is_own_revoked(&self) -> bool {
        self.own_revoked.load(Ordering::Acquire)
    }
}

/// Transport-facing whole-window ownership, never individual packet prefixes.
pub(crate) struct Subscription {
    pub(crate) id: u64,
    pub(crate) binding: EffectiveBinding,
    rx: Receiver<SubscriptionWindow>,
    revoke: SubscriptionRevokeHandle,
}
impl Subscription {
    /// Return a complete window without blocking the transport or producer.
    pub(crate) fn try_recv_window(&self) -> Result<Option<SubscriptionWindow>, SubscribeError> {
        match self.rx.try_recv() {
            Ok(lease) => Ok(Some(lease)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(SubscribeError::ProducerEnded),
        }
    }
    /// Synchronous fence: a producer seeing this flag cannot enqueue again.
    pub(crate) fn revoke(&self) {
        self.revoke.revoke();
    }
    pub(crate) fn revoke_handle(&self) -> SubscriptionRevokeHandle {
        self.revoke.clone()
    }
    pub(crate) fn is_revoked(&self) -> bool {
        self.revoke.is_revoked()
    }
    /// The effective output this subscription is bound to.
    pub(crate) fn output_id(&self) -> &str {
        &self.binding.output_id
    }
}
impl Drop for Subscription {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioSelection {
    All,
    ProgramMix,
}

struct Attach {
    binding: EffectiveBinding,
    audio_selection: AudioSelection,
    tx: SyncSender<SubscriptionWindow>,
    own_revoked: Arc<AtomicBool>,
    external: ExternalCancellation,
}
struct Peer {
    #[cfg(feature = "moq-output")]
    awaiting_wall_idr: bool,
    binding: EffectiveBinding,
    audio_selection: AudioSelection,
    output_index: usize,
    generation: u64,
    queue: BoundedBatchQueue,
    tx: SyncSender<SubscriptionWindow>,
    pending: Option<SubscriptionWindow>,
    own_revoked: Arc<AtomicBool>,
    external: ExternalCancellation,
    rejected: u64,
}
impl Peer {
    /// The single enqueue boundary. Both cancellation identities are re-checked
    /// here, so a revoke that raced with window assembly cannot enqueue.
    fn enqueueable(&self) -> bool {
        !self.own_revoked.load(Ordering::Acquire) && !self.external.is_cancelled()
    }
}
/// Reserve one peer slot against the global cap without an MSRV-newer atomic
/// API. Concurrent subscribers either take distinct slots or fail `Capacity`;
/// the release side is a single saturating-once decrement in the revoke handle.
fn try_reserve_slot(slots: &AtomicUsize) -> Result<(), SubscribeError> {
    let mut current = slots.load(Ordering::Acquire);
    loop {
        if current >= MAX_PEERS {
            return Err(SubscribeError::Capacity);
        }
        match slots.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return Ok(()),
            Err(observed) => current = observed,
        }
    }
}

/// Bounded ingress owned by the real optional encoder adapter. Clones share
/// the routing identity and loss fence; no output-clock lock or acknowledgement wait.
#[derive(Clone)]
pub(crate) struct OptionalWindowProducer {
    effective: EffectiveSnapshot,
    tx: SyncSender<OptionalWindow>,
    output_index: usize,
    generation: u64,
    lost: Arc<AtomicBool>,
}
struct OptionalWindow {
    output_index: usize,
    generation: u64,
    packets: Vec<EncodedPacket>,
    span: Duration,
    now: Instant,
    lost: bool,
}
impl OptionalWindowProducer {
    pub(crate) fn matches(
        &self,
        factory: &SubscriptionFactory,
        index: usize,
        generation: u64,
    ) -> bool {
        Arc::ptr_eq(&self.effective, &factory.effective)
            && self.output_index == index
            && self.generation == generation
    }
    /// Nonblocking, whole-window admission. Overflow fences recovery on the next
    /// drain; the caller must not retry a partially delivered window.
    pub(crate) fn offer_complete(
        &self,
        packets: Vec<EncodedPacket>,
        span: Duration,
        now: Instant,
    ) -> Result<(), SubscribeError> {
        use multiview_output::batch::{MAX_BATCH_BYTES, MAX_BATCH_PACKETS, MAX_BATCH_SPAN};
        if !self
            .effective
            .load()
            .effective
            .iter()
            .any(|b| b.output_index == self.output_index && b.config_generation == self.generation)
        {
            return Err(SubscribeError::Unavailable);
        }
        if packets.is_empty()
            || packets.len() > MAX_BATCH_PACKETS
            || span > MAX_BATCH_SPAN
            || packets.iter().map(EncodedPacket::len).sum::<usize>() > MAX_BATCH_BYTES
        {
            self.lost.store(true, Ordering::Release);
            return Err(SubscribeError::Capacity);
        }
        self.tx
            .try_send(OptionalWindow {
                output_index: self.output_index,
                generation: self.generation,
                packets,
                span,
                now,
                lost: self.lost.swap(false, Ordering::AcqRel),
            })
            .map_err(|e| {
                self.lost.store(true, Ordering::Release);
                match e {
                    TrySendError::Full(_) => SubscribeError::Capacity,
                    TrySendError::Disconnected(_) => SubscribeError::ProducerEnded,
                }
            })
    }
}

use multiview_control::output_routing::EncodedVideoWork;

#[derive(Default)]
struct VideoMeter {
    id: String,
    ended: AtomicBool,
    sequence: AtomicU64,
    packets: AtomicU64,
    bytes: AtomicU64,
    keyframes: AtomicU64,
}

impl VideoMeter {
    /// One writer (the owning dispatcher). No packet refs, allocation or waits.
    fn observe(&self, packets: &[EncodedPacket]) {
        let mut delta = EncodedVideoWork::default();
        for p in packets {
            if p.kind() == StreamKind::Video && !p.is_empty() {
                delta.packets += 1;
                delta.bytes = delta
                    .bytes
                    .saturating_add(u64::try_from(p.len()).unwrap_or(u64::MAX));
                delta.keyframes += u64::from(p.is_keyframe());
            }
        }
        if delta.packets == 0 {
            return;
        }
        self.sequence.fetch_add(1, Ordering::SeqCst);
        self.packets.fetch_add(delta.packets, Ordering::SeqCst);
        self.bytes.fetch_add(delta.bytes, Ordering::SeqCst);
        self.keyframes.fetch_add(delta.keyframes, Ordering::SeqCst);
        self.sequence.fetch_add(1, Ordering::SeqCst);
    }

    /// Omit rather than spin or expose a partial window during publication.
    fn read(&self) -> Option<EncodedVideoWork> {
        let seq = self.sequence.load(Ordering::SeqCst);
        if seq == 0 || seq % 2 != 0 {
            return None;
        }
        let work = EncodedVideoWork {
            windows: seq / 2,
            packets: self.packets.load(Ordering::SeqCst),
            bytes: self.bytes.load(Ordering::SeqCst),
            keyframes: self.keyframes.load(Ordering::SeqCst),
        };
        (seq == self.sequence.load(Ordering::SeqCst) && !self.ended.load(Ordering::Acquire))
            .then_some(work)
    }
}

type VideoMeters = Arc<[Option<VideoMeter>]>;

/// Off-clock handle for authenticated, effective-output lookup and attachment.
#[derive(Clone)]
pub struct SubscriptionFactory {
    video_meters: VideoMeters,
    optional_publisher_claimed: Arc<AtomicBool>,
    effective: EffectiveSnapshot,
    commands: SyncSender<Attach>,
    optional: SyncSender<OptionalWindow>,
    next_id: Arc<AtomicU64>,
    slots: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    /// Output indices whose windows are withheld now: a cast HEVC follower
    /// whose picture is not its parent's (sorted; any index).
    unaligned: Unaligned,
}
/// The withheld follower outputs, published by the consumer on change only
/// (wait-free load for readers).
pub(crate) type Unaligned = Arc<multiview_framestore::SwapCell<Arc<Vec<usize>>>>;
impl SubscriptionFactory {
    pub(crate) fn encoded_video(&self) -> std::collections::HashMap<String, EncodedVideoWork> {
        if self.closed.load(Ordering::Acquire) {
            return std::collections::HashMap::new();
        }
        self.video_meters
            .iter()
            .flatten()
            .filter_map(|m| Some((m.id.clone(), m.read()?)))
            .collect()
    }

    /// Whether output `index` is offered windows now (a follower aligned to
    /// its parent's picture; every other output always is).
    pub(crate) fn is_aligned(&self, index: usize) -> bool {
        self.unaligned.load().binary_search(&index).is_err()
    }
    /// Claim once per factory lifecycle, including all cloned handles. Never
    /// reset: a replacement owner would lose the retired-index watermark.
    pub(crate) fn claim_optional_publisher(&self) -> bool {
        self.optional_publisher_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Create the real adapter ingress before registration; registration validates
    /// that this handle belongs to this registry and exact routing key.
    pub(crate) fn optional_producer(
        &self,
        output_index: usize,
        generation: u64,
    ) -> OptionalWindowProducer {
        OptionalWindowProducer {
            effective: Arc::clone(&self.effective),
            tx: self.optional.clone(),
            output_index,
            generation,
            lost: Arc::new(AtomicBool::new(false)),
        }
    }
    pub(crate) fn snapshot(&self) -> Arc<EffectiveSnapshotState> {
        self.effective.load()
    }

    /// `Program` has no arbitrary first-output fallback; `Input` has no
    /// independent encoded key in this output registry.
    /// Resolve effective immutable codec/dependency metadata BEFORE authorization
    /// without allocating demand or a peer slot.
    pub(crate) fn resolve(&self, scope: &WhepScope) -> Result<EffectiveBinding, SubscribeError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(SubscribeError::ProducerEnded);
        }
        let WhepScope::Output(id) = scope else {
            return Err(SubscribeError::UnsupportedScope);
        };
        self.effective
            .load()
            .effective
            .iter()
            .find(|b| b.output_id == *id)
            .cloned()
            .ok_or(SubscribeError::Unavailable)
    }
    pub(crate) fn subscribe(
        &self,
        scope: &WhepScope,
        generation: u64,
    ) -> Result<Subscription, SubscribeError> {
        self.subscribe_with_revocation(scope, generation, Arc::new(AtomicBool::new(false)))
    }
    /// Share the exact revocation identity with the external transport fence.
    /// The supplied flag is observed READ-ONLY: the transport remains the only
    /// writer of its own fence, so its cancellation waiters are always woken by
    /// its own revoke. No second cancellation state can diverge.
    pub(crate) fn subscribe_with_revocation(
        &self,
        scope: &WhepScope,
        generation: u64,
        external_cancelled: Arc<AtomicBool>,
    ) -> Result<Subscription, SubscribeError> {
        self.subscribe_with_close_boundary(scope, generation, external_cancelled, || {})
    }
    /// Program previews reserve only the mixed audio stream. Output subscriptions
    /// use the unfiltered path above and keep every discrete track.
    pub(crate) fn subscribe_program_with_revocation(
        &self,
        scope: &WhepScope,
        generation: u64,
        external_cancelled: Arc<AtomicBool>,
    ) -> Result<Subscription, SubscribeError> {
        self.subscribe_selected(
            scope,
            generation,
            external_cancelled,
            AudioSelection::ProgramMix,
            || {},
        )
    }
    fn subscribe_with_close_boundary(
        &self,
        scope: &WhepScope,
        generation: u64,
        external_cancelled: Arc<AtomicBool>,
        before_enqueue: impl FnOnce(),
    ) -> Result<Subscription, SubscribeError> {
        self.subscribe_selected(
            scope,
            generation,
            external_cancelled,
            AudioSelection::All,
            before_enqueue,
        )
    }
    fn subscribe_selected(
        &self,
        scope: &WhepScope,
        generation: u64,
        external_cancelled: Arc<AtomicBool>,
        audio_selection: AudioSelection,
        before_enqueue: impl FnOnce(),
    ) -> Result<Subscription, SubscribeError> {
        let binding = self.resolve(scope)?;
        if binding.video.reorder != crate::rendition_workers::ReorderBound::NoReorder {
            return Err(SubscribeError::Unavailable);
        }
        if generation != binding.config_generation {
            return Err(SubscribeError::StaleGeneration);
        }
        try_reserve_slot(&self.slots)?;
        let external = ExternalCancellation::observe(external_cancelled);
        if external.is_cancelled() {
            self.slots.fetch_sub(1, Ordering::AcqRel);
            return Err(SubscribeError::Unavailable);
        }
        let (tx, rx) = mpsc::sync_channel(WINDOW_HANDOFF);
        let own_revoked = Arc::new(AtomicBool::new(false));
        let id = self.next_id.fetch_add(1, Ordering::AcqRel);
        if id == u64::MAX {
            self.slots.fetch_sub(1, Ordering::AcqRel);
            return Err(SubscribeError::Capacity);
        }
        before_enqueue();
        self.commands
            .try_send(Attach {
                binding: binding.clone(),
                audio_selection,
                tx,
                own_revoked: Arc::clone(&own_revoked),
                external: external.clone(),
            })
            .map_err(|err| {
                self.slots.fetch_sub(1, Ordering::AcqRel);
                match err {
                    TrySendError::Full(_) => SubscribeError::Capacity,
                    TrySendError::Disconnected(_) => SubscribeError::ProducerEnded,
                }
            })?;
        if self.closed.load(Ordering::Acquire) {
            own_revoked.store(true, Ordering::Release);
            self.slots.fetch_sub(1, Ordering::AcqRel);
            return Err(SubscribeError::ProducerEnded);
        }
        Ok(Subscription {
            id,
            binding,
            rx,
            revoke: SubscriptionRevokeHandle {
                own_revoked,
                external,
                released: Arc::new(AtomicBool::new(false)),
                slots: Arc::clone(&self.slots),
            },
        })
    }
    /// Subscriptions holding a peer slot right now (bounded by [`MAX_PEERS`]).
    pub(crate) fn slots_in_use(&self) -> usize {
        self.slots.load(Ordering::Acquire)
    }
    /// The immutable effective snapshot this factory serves. Read-only by
    /// design: an additive caller (optional preview registration) composes a NEW
    /// snapshot over it and never mutates this one, so production bindings,
    /// their dependencies and their generation are preserved exactly.
    #[must_use]
    pub(crate) fn effective(&self) -> Arc<Vec<EffectiveBinding>> {
        self.effective.load().effective.clone()
    }

    /// Publish `effective` as this run's admitted snapshot and return the
    /// generation it now serves — the producer-side ACK: once this returns, the
    /// producer's `reconcile`/`offer_complete` load the new snapshot, so a peer
    /// attached to a binding in it can be routed. One atomic store, never a
    /// block on the output clock, and the same `Attach` channel, peer-slot
    /// counter and id source stay shared, so production peers are untouched.
    pub(crate) fn publish_effective(
        &self,
        effective: Vec<EffectiveBinding>,
        generation: u64,
    ) -> u64 {
        self.effective.store(Arc::new(EffectiveSnapshotState {
            effective: Arc::new(effective),
            generation,
        }));
        generation
    }

    /// The effective-configuration generation this factory serves. A subscriber
    /// that resolved against another generation is refused `StaleGeneration`.
    pub(crate) fn generation(&self) -> u64 {
        self.effective.load().generation
    }
    /// Every admitted effective binding, in binding order — the admitted-only
    /// catalogue, as an immutable snapshot of this factory's single instance.
    /// Internal, never-subscribable outputs (the synthetic `program.ts` anchor)
    /// are absent by construction. Read-only: resolving or listing allocates no
    /// demand and takes no peer slot.
    pub(crate) fn admitted(&self) -> Arc<Vec<EffectiveBinding>> {
        self.effective.load().effective.clone()
    }
}

/// Monotonic per-process effective-configuration generation. Each egress build
/// advances it, so a subscriber (or ABR profile) that resolved against a
/// previous effective configuration is refused by the rebuilt registry rather
/// than silently attaching to a different one.
pub(crate) fn next_run_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::AcqRel)
}

/// Off-clock rendezvous between the bake consumer (publisher) and the control
/// plane (reader, e.g. the MoQ/WHEP startup). The consumer stores this run's
/// factory once, before the first window; the reader loads it lock-free and
/// never blocks the producer (invariants #1/#10).
pub type WindowSubscriptionSlot = Arc<SwapCell<Option<Arc<SubscriptionFactory>>>>;
#[must_use]
pub(crate) fn window_subscription_slot() -> WindowSubscriptionSlot {
    Arc::new(SwapCell::empty())
}

/// One authoritative effective snapshot: the admitted bindings AND the
/// generation they were published for.
#[derive(Debug, Default)]
pub(crate) struct EffectiveSnapshotState {
    /// The admitted bindings, in binding order.
    pub(crate) effective: Arc<Vec<EffectiveBinding>>,
    /// The generation this snapshot serves.
    pub(crate) generation: u64,
}

/// The SINGLE authority on which bindings are admitted right now. The producer
/// read path (`reconcile`, `offer_complete`, peer admission) and the resolver
/// load THIS cell, so a registration published mid-run is visible to the
/// producer without a second copy of the truth. Per-binding `config_generation`
/// stays the authority for staleness, so publishing a new snapshot never
/// invalidates an already-attached production peer.
pub(crate) type EffectiveSnapshot = Arc<SwapCell<Arc<EffectiveSnapshotState>>>;

/// Build the shared snapshot cell an egress build publishes through.
#[must_use]
pub(crate) fn effective_snapshot(
    effective: Vec<EffectiveBinding>,
    generation: u64,
) -> EffectiveSnapshot {
    Arc::new(SwapCell::new(Arc::new(EffectiveSnapshotState {
        effective: Arc::new(effective),
        generation,
    })))
}
/// Producer-owned queue registry. Only the off-clock dispatcher calls its methods.
///
/// Retention is bounded globally by construction: at most [`MAX_PEERS`] peers,
/// each with one `BoundedBatchQueue` whose own packet/byte/age caps are the
/// enforced limits. Referenced bytes are charged to that peer's queue and
/// released by the [`BatchLease`] drop, so a stalled transport can only lose its
/// own windows.
pub(crate) struct OutputWindowRegistry {
    effective: EffectiveSnapshot,
    commands: Receiver<Attach>,
    optional: Receiver<OptionalWindow>,
    peers: Vec<Peer>,
    rejected_windows: u64,
    closed: Arc<AtomicBool>,
    /// See [`SubscriptionFactory::is_aligned`].
    unaligned: Unaligned,
}
impl OutputWindowRegistry {
    /// Publish whether output `index` is aligned (see
    /// [`SubscriptionFactory::is_aligned`]). Called on a change only; one
    /// small copy and a wait-free swap (off the output clock).
    pub(crate) fn set_aligned(&self, index: usize, aligned: bool) {
        let current = self.unaligned.load();
        let found = current.binary_search(&index);
        let next = match (found, aligned) {
            (Ok(at), true) => {
                let mut next = current.as_ref().clone();
                next.remove(at);
                next
            }
            (Err(at), false) => {
                let mut next = current.as_ref().clone();
                next.insert(at, index);
                next
            }
            _ => return,
        };
        self.unaligned.store(Arc::new(next));
    }
    /// # Errors
    /// [`SubscribeError::Unavailable`] for an empty or self-inconsistent
    /// effective snapshot (duplicate output id, zero geometry, empty codec).
    /// An **empty** snapshot is valid: a display-only or unconfigured run has no
    /// admitted rendition, so every scope resolves to the typed `Unavailable`
    /// instead of failing the run. Every non-empty binding must carry this
    /// registry's `generation` — a binding resolved against another effective
    /// configuration is refused rather than substituted.
    ///
    /// # Errors
    /// [`SubscribeError::Unavailable`] for a self-inconsistent snapshot
    /// (duplicate output id, zero geometry, empty codec identity, or a binding
    /// whose `config_generation` is not `generation`).
    pub(crate) fn new(
        effective: Vec<EffectiveBinding>,
        generation: u64,
    ) -> Result<(Self, SubscriptionFactory), SubscribeError> {
        let mut ids = std::collections::HashSet::new();
        if generation == 0
            || effective
                .iter()
                .any(|b| !admissible(b, generation, &mut ids))
        {
            return Err(SubscribeError::Unavailable);
        }
        Ok(Self::bare(effective, generation))
    }
    /// Build the registry pair from an already-validated snapshot. Only the
    /// validating constructor and the tap's filtering path call this; an empty
    /// snapshot is valid (a display-only run has no subscribable rendition).
    pub(crate) fn bare(
        effective: Vec<EffectiveBinding>,
        generation: u64,
    ) -> (Self, SubscriptionFactory) {
        let (tx, commands) = mpsc::sync_channel(COMMAND_DEPTH);
        let (optional_tx, optional) = mpsc::sync_channel(OPTIONAL_INGRESS_DEPTH);
        // ONE cell, shared by the producer registry and the factory handle:
        // neither side keeps a private copy of the admitted set.
        let snapshot = effective_snapshot(effective, generation);
        let closed = Arc::new(AtomicBool::new(false));
        let unaligned: Unaligned =
            Arc::new(multiview_framestore::SwapCell::new(Arc::new(Vec::new())));
        (
            Self {
                effective: Arc::clone(&snapshot),
                commands,
                optional,
                peers: Vec::new(),
                rejected_windows: 0,
                closed: closed.clone(),
                unaligned: Arc::clone(&unaligned),
            },
            SubscriptionFactory {
                video_meters: Arc::default(),
                effective: snapshot,
                commands: tx,
                optional: optional_tx,
                next_id: Arc::new(AtomicU64::new(1)),
                slots: Arc::new(AtomicUsize::new(0)),
                closed,
                optional_publisher_claimed: Arc::new(AtomicBool::new(false)),
                unaligned,
            },
        )
    }
    /// Drain bounded commands; called once at each complete encoded window.
    fn reconcile(&mut self) {
        if self.closed.load(Ordering::Acquire) {
            while let Ok(attach) = self.commands.try_recv() {
                attach.own_revoked.store(true, Ordering::Release);
            }
            return;
        }
        for _ in 0..COMMAND_DEPTH {
            let Ok(attach) = self.commands.try_recv() else {
                break;
            };
            // A binding removed or replaced by a newer effective generation is
            // never admitted; the control plane must re-resolve.
            let still_effective = self
                .effective
                .load()
                .effective
                .iter()
                .any(|b| b == &attach.binding);
            if !still_effective
                || attach.own_revoked.load(Ordering::Acquire)
                || attach.external.is_cancelled()
            {
                continue;
            }
            debug_assert!(self.peers.len() < MAX_PEERS);
            self.peers.push(Peer {
                #[cfg(feature = "moq-output")]
                awaiting_wall_idr: attach.binding.output_index
                    >= crate::monitor_wall::WALL_INDEX_BASE
                    && attach.binding.output_id == crate::monitor_wall::WALL_OUTPUT_ID
                    && attach.binding.bus_id == crate::monitor_wall::WALL_BUS_ID,
                binding: attach.binding.clone(),
                audio_selection: attach.audio_selection,
                output_index: attach.binding.output_index,
                generation: attach.binding.config_generation,
                queue: match attach.binding.video.recovery {
                    Some(gate) => BoundedBatchQueue::new().with_recovery_gate(gate),
                    // No verifiable RAP for this codec: the queue fails closed
                    // after a loss instead of trusting a KEY flag.
                    None => BoundedBatchQueue::new(),
                },
                tx: attach.tx,
                pending: None,
                own_revoked: attach.own_revoked,
                external: attach.external,
                rejected: 0,
            });
        }
        let snapshot = self.effective.load();
        self.peers.retain_mut(|peer| {
            if peer.enqueueable() && snapshot.effective.iter().any(|b| b == &peer.binding) {
                true
            } else {
                // Close the peer's queue and drop its sender: the transport's
                // next `try_recv_window` observes a definite end, and the dropped
                // lease releases exactly the bytes it still owned.
                peer.queue.close();
                false
            }
        });
    }
    /// Offer a fully proven, selected AV window BEFORE physical output admission.
    /// Packets are already shared immutable refs to one rendition allocation;
    /// only the peer's own queue may reject it. Never waits on a peer or a lock.
    ///
    /// `window` is the exact assembled window the dispatcher is about to admit
    /// to the physical binding (video key first, then the binding's selected
    /// audio in stable order). Nothing is re-encoded or re-ordered here.
    pub(crate) fn offer_complete(
        &mut self,
        output_index: usize,
        generation: u64,
        window: &[EncodedPacket],
        media_span: Duration,
        now: Instant,
    ) {
        self.reconcile();
        if !self
            .effective
            .load()
            .effective
            .iter()
            .any(|b| b.output_index == output_index && b.config_generation == generation)
        {
            return;
        }
        #[cfg(feature = "moq-output")]
        let mut wall_idr = None;
        for peer in &mut self.peers {
            if peer.output_index != output_index
                || peer.generation != generation
                || !peer.enqueueable()
            {
                continue;
            }
            // A warm video-only wall may already be mid-GOP. A clean peer
            // queue has no loss to recover from, but no decoder history either.
            #[cfg(feature = "moq-output")]
            if peer.awaiting_wall_idr
                && !*wall_idr.get_or_insert_with(|| {
                    window
                        .first()
                        .filter(|p| p.kind() == StreamKind::Video)
                        .and_then(EncodedPacket::payload)
                        .is_some_and(|au| {
                            multiview_ffmpeg::is_idr(au, CodecKind::H264, NalFraming::AnnexB)
                        })
                })
            {
                continue;
            }
            let mut owned = Vec::with_capacity(window.len());
            let mut failed = false;
            for packet in window {
                if peer.audio_selection == AudioSelection::ProgramMix
                    && matches!(packet.kind(), StreamKind::AudioTrack(_))
                {
                    continue;
                }
                if let Ok(copy) = packet.clone_shared_ref() {
                    owned.push(copy);
                } else {
                    failed = true;
                    break;
                }
            }
            // Re-check at the enqueue boundary: a revoke that raced with the
            // copy above must not enqueue, and its partial copy is dropped here.
            if failed || !peer.enqueueable() {
                peer.queue.report_loss(OfferError::ProducerLoss);
                peer.rejected = peer.rejected.saturating_add(1);
                self.rejected_windows = self.rejected_windows.saturating_add(1);
                continue;
            }
            if peer.queue.offer_emitted(owned, media_span, now).is_err() {
                peer.rejected = peer.rejected.saturating_add(1);
                self.rejected_windows = self.rejected_windows.saturating_add(1);
            } else {
                #[cfg(feature = "moq-output")]
                {
                    peer.awaiting_wall_idr = false;
                }
            }
        }
        // Hand every already-admitted window to its transport. This is repeated
        // once per output tick by `pump`, so a subscriber whose channel the
        // transport has drained still receives the queued tail after the encoder
        // goes quiet — no window can sit indefinitely in `pending`/queue.
        self.pump_peers(now);
    }

    /// Move already-admitted windows to their transports without waiting on any
    /// peer. Called after every producer window AND once per output tick (from
    /// the tap's `pump`), which is what makes a quiet producer safe: a subscriber
    /// that has drained its channel still gets the admitted tail.
    ///
    /// A full transport channel keeps at most one lease in `pending` (bounded, no
    /// blind growth); the window's own age bound then decides between delivery and
    /// an explicit whole-window loss.
    pub(crate) fn pump(&mut self, now: Instant) {
        self.reconcile();
        for _ in 0..OPTIONAL_INGRESS_DEPTH {
            let Ok(window) = self.optional.try_recv() else {
                break;
            };
            if window.lost {
                self.report_loss(window.output_index, OfferError::ProducerLoss);
            }
            self.offer_complete(
                window.output_index,
                window.generation,
                &window.packets,
                window.span,
                window.now,
            );
        }
        self.pump_peers(now);
    }
    fn pump_peers(&mut self, now: Instant) {
        for peer in &mut self.peers {
            if !peer.enqueueable() {
                continue;
            }
            if let Some(lease) = peer.pending.take() {
                match peer.tx.try_send(lease) {
                    Ok(()) => {}
                    Err(TrySendError::Full(lease)) => {
                        peer.pending = Some(lease);
                        continue;
                    }
                    Err(TrySendError::Disconnected(_)) => continue,
                }
            }
            if let Ok(Some(lease)) = peer.queue.pop_at(now) {
                let generation = peer.generation;
                let window = SubscriptionWindow {
                    media_span: lease.batch().media_span(),
                    permit: Arc::new(lease),
                    config_generation: generation,
                };
                if let Err(TrySendError::Full(window)) = peer.tx.try_send(window) {
                    peer.pending = Some(window);
                }
            }
        }
    }
    /// Mirror a producer-declared media loss onto the subscribers of one output
    /// so a transport cannot resume on a non-RAP after an invalid window.
    pub(crate) fn report_loss(&mut self, output_index: usize, reason: OfferError) {
        for peer in &mut self.peers {
            if peer.output_index == output_index {
                peer.queue.report_loss(reason);
                peer.rejected = peer.rejected.saturating_add(1);
                self.rejected_windows = self.rejected_windows.saturating_add(1);
            }
        }
    }
    /// A non-loss mux discontinuity on every subscription of one output (see
    /// [`WindowDelivery::mark_discontinuity`]).
    pub(crate) fn mark_discontinuity(&mut self, output_index: usize, reason: OfferError) {
        for peer in &mut self.peers {
            if peer.output_index == output_index {
                peer.queue.mark_discontinuity(reason);
            }
        }
    }
    /// End every subscription of one output (a cast HEVC follower that can
    /// no longer carry its parent's picture): each transport sees a definite
    /// end and its receiver attaches again (to the parent's own rendition).
    pub(crate) fn end_output(&mut self, output_index: usize) {
        self.reconcile();
        self.peers.retain_mut(|peer| {
            if peer.output_index == output_index {
                peer.own_revoked.store(true, Ordering::Release);
                peer.queue.close();
                false
            } else {
                true
            }
        });
    }
    /// Every subscription ended by the registry itself (run finished/aborted).
    pub(crate) fn close(&mut self) {
        self.closed.store(true, Ordering::Release);
        for peer in &mut self.peers {
            peer.own_revoked.store(true, Ordering::Release);
            peer.queue.close();
        }
        self.peers.clear();
        while let Ok(attach) = self.commands.try_recv() {
            attach.own_revoked.store(true, Ordering::Release);
        }
    }
    pub(crate) fn rejected_windows(&self) -> u64 {
        self.rejected_windows
    }
    pub(crate) fn active_peers(&self) -> usize {
        self.peers.len()
    }
    /// Total packets and referenced bytes still retained by peers, including
    /// in-flight leases. Goes to zero once every window and lease is dropped.
    pub(crate) fn retained(&self) -> (usize, usize) {
        self.peers.iter().fold((0, 0), |(packets, bytes), peer| {
            let (peer_packets, peer_bytes) = peer.queue.reserved();
            (
                packets.saturating_add(peer_packets),
                bytes.saturating_add(peer_bytes),
            )
        })
    }
}
impl Drop for OutputWindowRegistry {
    fn drop(&mut self) {
        self.close();
    }
}

/// Whether one effective binding may be admitted into a registry that serves
/// `generation`. `ids` accumulates the ids already admitted, so a duplicate is
/// refused instead of shadowing the binding that resolved first.
fn admissible(
    binding: &EffectiveBinding,
    generation: u64,
    ids: &mut std::collections::HashSet<String>,
) -> bool {
    binding.config_generation == generation
        && binding.video.coded_width > 0
        && binding.video.coded_height > 0
        && !binding.video.codec.is_empty()
        && ids.insert(binding.output_id.clone())
}

/// Everything one egress build knows about its effective outputs, in final
/// runner order. Every field is an *opened* runtime snapshot: the encoder's own
/// codec parameters and time base, its verified reorder proof, the running
/// audio-bus format and the declared track identities.
pub(crate) struct OpenedRenditions<'a> {
    /// Configured output id per runner; `None` is an internal sink (the
    /// synthetic `program.ts` anchor) that no scope may resolve to.
    pub(crate) binding_ids: &'a [Option<String>],
    /// The opened video key each runner selects.
    pub(crate) video_keys: &'a [usize],
    /// Opened video encoder snapshots, indexed by video key.
    pub(crate) video: &'a [(StreamCodecParameters, Rational)],
    /// Actual cadence of the clock that feeds these opened encoders.
    pub(crate) cadence: Rational,
    /// Verified no-reorder proof per video key.
    pub(crate) video_reorder: &'a [crate::rendition_workers::ReorderBound],
    /// Per output index: the opened program-audio stream it carries, at its
    /// selected bit rate (#151). Empty when this run encodes no audio.
    pub(crate) audio: &'a [(StreamCodecParameters, Rational)],
    /// Opened discrete track encoders, in stable stream order.
    pub(crate) audio_tracks: &'a [(StreamCodecParameters, Rational)],
    /// The running program-bus PCM format (audio geometry, never requested config).
    pub(crate) bus: Option<AudioFormat>,
    /// Declared discrete track identities, in the same order as `audio_tracks`.
    pub(crate) declared_tracks: &'a [String],
    /// Per output index: the audio streams that output carries, with the
    /// language and label it advertises. An index with no entry carries every
    /// opened stream.
    pub(crate) output_audio_meta: &'a [Vec<AudioMeta>],
    /// The run's program/source authorization axes.
    pub(crate) dependencies: &'a [Dependency],
    /// The effective-configuration generation of this build.
    pub(crate) generation: u64,
}
impl OpenedRenditions<'_> {
    /// The effective bindings of this build, in runner order. Bindings the
    /// registry cannot admit are omitted entirely: resolution is fail-closed, so
    /// an omitted output is `Unavailable` rather than mis-described.
    pub(crate) fn bindings(&self) -> Vec<EffectiveBinding> {
        let mut bindings = Vec::with_capacity(self.binding_ids.len());
        for (index, id) in self.binding_ids.iter().enumerate() {
            let Some(id) = id.as_ref() else {
                // Internal sink: never subscribable.
                continue;
            };
            let Some(&key) = self.video_keys.get(index) else {
                continue;
            };
            let Some((params, time_base)) = self.video.get(key) else {
                continue;
            };
            let reorder = self
                .video_reorder
                .get(key)
                .copied()
                .unwrap_or(crate::rendition_workers::ReorderBound::Unknown);
            let Some(video) =
                VideoDescriptor::from_opened(params, *time_base, reorder, self.cadence)
            else {
                continue;
            };
            let mut audio = Vec::new();
            if let (Some((params, time_base)), Some(bus)) = (self.audio.get(index), self.bus) {
                audio.push(AudioDescriptor::from_opened(
                    multiview_config::MAIN_PROGRAM,
                    StreamKind::Audio,
                    params,
                    *time_base,
                    bus,
                ));
                for (track_index, (params, time_base)) in self.audio_tracks.iter().enumerate() {
                    let kind = u16::try_from(track_index)
                        .map_or(StreamKind::Audio, StreamKind::AudioTrack);
                    let track = self
                        .declared_tracks
                        .get(track_index)
                        .cloned()
                        .unwrap_or_else(|| format!("track-{track_index}"));
                    audio.push(AudioDescriptor::from_opened(
                        &track, kind, params, *time_base, bus,
                    ));
                }
            }
            if let Some(meta) = self.output_audio_meta.get(index) {
                for (slot, descriptor) in audio.iter_mut().enumerate() {
                    match meta.iter().find(|m| m.slot == slot) {
                        Some(m) => {
                            descriptor.language.clone_from(&m.language);
                            descriptor.title.clone_from(&m.title);
                        }
                        None => descriptor.carried = false,
                    }
                }
            }
            let mut dependencies = self.dependencies.to_vec();
            dependencies.push(Dependency {
                kind: DependencyKind::Output,
                id: id.clone(),
            });
            bindings.push(EffectiveBinding {
                program_id: multiview_config::MAIN_PROGRAM.to_owned(),
                bus_id: multiview_config::MAIN_PROGRAM.to_owned(),
                output_id: id.clone(),
                output_index: index,
                config_generation: self.generation,
                video,
                audio,
                dependencies,
            });
        }
        bindings
    }
}

/// The decoder record of a pending binding from one emitted Annex-B
/// random-access point: codec string, configuration record and codec kind.
fn initial_record(codec_id: &str, payload: &[u8]) -> Option<(String, Vec<u8>, CodecKind)> {
    match codec_id {
        "H264" => multiview_ffmpeg::codec_metadata::AvcDecoderConfig::from_initial_rap(payload)
            .map(|c| (c.codec, c.description, CodecKind::H264)),
        "HEVC" => multiview_ffmpeg::codec_metadata::HevcDecoderConfig::from_initial_rap(payload)
            .map(|c| (c.codec, c.description, CodecKind::Hevc)),
        _ => None,
    }
}

/// Thin [`WindowDelivery`] decorator: forward every complete window to the real
/// per-binding delivery and mirror the SAME assembled window into the off-clock
/// subscription registry. It adds no queue, thread, encoder or packet copy on
/// the physical path — a subscriber that cannot take its window loses that
/// window only.
pub(crate) struct OutputWindowTap<D: WindowDelivery> {
    video_meters: VideoMeters,
    delivery: D,
    registry: OutputWindowRegistry,
    config_generation: u64,
    pending_metadata: Vec<(EffectiveBinding, usize)>,
    /// Binding indices at or above this have no physical sink: codec
    /// alternatives assembled only for registry subscribers (cast's shared
    /// HEVC rendition). `usize::MAX`: every binding is physical.
    physical: usize,
}
impl<D: WindowDelivery> OutputWindowTap<D> {
    /// Wrap the physical delivery exactly once. Every binding that is not
    /// admissible for `config_generation` (wrong generation, duplicate id, no
    /// geometry, empty codec identity) is DROPPED rather than substituted, so an
    /// inconsistent snapshot degrades to fewer subscribable outputs — never to a
    /// panic on the production path.
    pub(crate) fn new(
        delivery: D,
        effective: Vec<EffectiveBinding>,
        config_generation: u64,
    ) -> (Self, SubscriptionFactory) {
        let mut ids = std::collections::HashSet::new();
        let effective: Vec<EffectiveBinding> = effective
            .into_iter()
            .filter(|binding| admissible(binding, config_generation, &mut ids))
            .collect();
        let (pending, effective): (Vec<_>, Vec<_>) = effective.into_iter().partition(|binding| {
            matches!(binding.video.codec_id.as_str(), "H264" | "HEVC")
                && binding.video.config.is_none()
        });
        let (registry, factory) = OutputWindowRegistry::bare(effective, config_generation);
        (
            Self {
                video_meters: Arc::default(),
                delivery,
                registry,
                config_generation,
                pending_metadata: pending.into_iter().map(|b| (b, 0)).collect(),
                physical: usize::MAX,
            },
            factory,
        )
    }
    /// Bindings from `physical` up are registry-only: their windows, losses
    /// and discontinuities reach subscribers, never a physical delivery.
    #[must_use]
    pub(crate) fn with_physical_bindings(mut self, physical: usize) -> Self {
        self.physical = physical;
        self
    }
    /// Install before publishing the factory. Meter physical bindings even
    /// when the codec is not eligible for the subscription catalogue.
    pub(crate) fn observe_physical(
        mut self,
        factory: &mut SubscriptionFactory,
        ids: &[Option<String>],
    ) -> Self {
        let physical = ids.iter().take(self.physical);
        let mut counts = std::collections::HashMap::new();
        for id in physical.clone().flatten() {
            *counts.entry(id).or_insert(0_usize) += 1;
        }
        self.video_meters = physical
            .map(|item| {
                let id = item.as_ref()?;
                if id.is_empty() || counts.get(id) != Some(&1) {
                    return None;
                }
                Some(VideoMeter {
                    id: id.clone(),
                    ..VideoMeter::default()
                })
            })
            .collect();
        factory.video_meters = Arc::clone(&self.video_meters);
        self
    }

    fn is_virtual(&self, output_index: usize) -> bool {
        output_index >= self.physical
    }
    pub(crate) fn registry(&self) -> &OutputWindowRegistry {
        &self.registry
    }
    /// See [`OutputWindowRegistry::set_aligned`].
    pub(crate) fn set_aligned(&self, index: usize, aligned: bool) {
        self.registry.set_aligned(index, aligned);
    }
    /// See [`OutputWindowRegistry::end_output`].
    pub(crate) fn end_output(&mut self, index: usize) {
        if let Some(Some(meter)) = self.video_meters.get(index) {
            meter.ended.store(true, Ordering::Release);
        }
        self.registry.end_output(index);
    }
}
impl<D: WindowDelivery> WindowDelivery for OutputWindowTap<D> {
    fn offer_window(
        &mut self,
        output_index: usize,
        generation: u64,
        packets: Vec<EncodedPacket>,
        media_span: Duration,
        now: Instant,
    ) -> Result<(), multiview_output::batch::EmissionError> {
        // Inspect at most 32 complete windows and 4 MiB per candidate packet.
        // No packet retention, extra encoder, sleep, or clock-side wait.
        let mut admitted = Vec::new();
        self.pending_metadata.retain_mut(|(binding, attempts)| {
            if binding.output_index != output_index {
                return true;
            }
            *attempts += 1;
            let mut inspected_bytes = 0_usize;
            for packet in packets.iter().take(64) {
                if packet.kind() != StreamKind::Video || !packet.is_keyframe() {
                    continue;
                }
                let Some(payload) = packet.payload() else {
                    continue;
                };
                inspected_bytes = inspected_bytes.saturating_add(payload.len());
                if inspected_bytes > 4 * 1024 * 1024 {
                    break;
                }
                if let Some((codec, config, kind)) =
                    initial_record(&binding.video.codec_id, payload)
                {
                    binding.video.codec = codec;
                    binding.video.config = Some(config);
                    binding.video.framing = NalFraming::AnnexB;
                    binding.video.recovery = Some(RecoveryGate::StrictRap {
                        codec: kind,
                        framing: NalFraming::AnnexB,
                    });
                    admitted.push(binding.clone());
                    return false;
                }
            }
            *attempts < 32
        });
        if !admitted.is_empty() {
            let snapshot = self.registry.effective.load();
            let mut effective = snapshot.effective.as_ref().clone();
            effective.extend(admitted);
            self.registry
                .effective
                .store(Arc::new(EffectiveSnapshotState {
                    effective: Arc::new(effective),
                    generation: snapshot.generation,
                }));
        }
        // Mirror first: it cannot wait, and the physical binding's own admission
        // is the authoritative outcome the dispatcher reports.
        self.registry.offer_complete(
            output_index,
            self.config_generation,
            &packets,
            media_span,
            now,
        );
        if self.is_virtual(output_index) {
            return Ok(());
        }
        if let Some(Some(meter)) = self.video_meters.get(output_index) {
            meter.observe(&packets);
        }
        self.delivery
            .offer_window(output_index, generation, packets, media_span, now)
    }
    fn report_loss(&mut self, output_index: usize, reason: OfferError) {
        self.registry.report_loss(output_index, reason);
        if !self.is_virtual(output_index) {
            self.delivery.report_loss(output_index, reason);
        }
    }
    fn mark_discontinuity(&mut self, output_index: usize, reason: OfferError) {
        self.registry.mark_discontinuity(output_index, reason);
        if !self.is_virtual(output_index) {
            self.delivery.mark_discontinuity(output_index, reason);
        }
    }
    fn mark_config_change(
        &mut self,
        output_index: usize,
        params: Option<multiview_ffmpeg::StreamCodecParameters>,
    ) {
        self.registry
            .mark_discontinuity(output_index, OfferError::DecoderConfigChanged);
        if !self.is_virtual(output_index) {
            self.delivery.mark_config_change(output_index, params);
        }
    }
    fn take_discontinuity(
        &mut self,
        output_index: usize,
    ) -> Option<multiview_output::batch::Discontinuity> {
        if self.is_virtual(output_index) {
            return None;
        }
        self.delivery.take_discontinuity(output_index)
    }
    fn generation(&self, output_index: usize) -> u64 {
        if self.is_virtual(output_index) {
            return 0;
        }
        self.delivery.generation(output_index)
    }
    fn statuses(&self) -> Vec<crate::binding_delivery::BindingStatus> {
        self.delivery.statuses()
    }
    fn follower_alignment(&mut self, output_index: usize, aligned: bool, end: bool) {
        self.set_aligned(output_index, aligned);
        if end {
            self.end_output(output_index);
        }
    }
    fn pump(&mut self, now: Instant) {
        // One output tick has passed: hand any admitted tail to its transport even
        // though no new window was offered (a quiet encoder must not strand it).
        self.registry.pump(now);
        self.delivery.pump(now);
    }
    fn finish(&mut self) {
        self.registry.close();
        self.delivery.finish();
    }
    fn abort(&mut self) {
        self.registry.close();
        self.delivery.abort();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]
    use super::*;
    use ffmpeg_next::codec::packet::{Flags, Packet};
    use multiview_ffmpeg::CodecKind;

    /// The effective-configuration generation these fixtures belong to.
    const GENERATION: u64 = 7;

    /// A registry that already carries the fixture bindings' generation, so a
    /// test never has to restate it.
    fn registry(
        effective: Vec<EffectiveBinding>,
    ) -> Result<(OutputWindowRegistry, SubscriptionFactory), SubscribeError> {
        OutputWindowRegistry::new(effective, GENERATION)
    }

    #[test]
    fn audio_bitrate_is_only_the_actual_opened_value() {
        let config = multiview_output::AudioEncodeConfig::aac(48_000, 2, 128_000);
        let encoder = multiview_output::AudioRenditionEncoder::new(&config).unwrap();
        let descriptor = AudioDescriptor::from_opened(
            "program",
            StreamKind::Audio,
            encoder.codec_params(),
            encoder.time_base(),
            AudioFormat::new(48_000, multiview_audio::format::ChannelLayout::Stereo),
        );
        assert_eq!(
            descriptor.bitrate_bps,
            encoder.codec_params().opened_bit_rate()
        );
        assert_eq!(descriptor.bitrate_bps, Some(128_000));
        assert_eq!(binding("unknown", 0).audio[0].bitrate_bps, None);
    }

    #[test]
    fn close_between_resolve_and_enqueue_refunds_slot_and_fences_pending_command() {
        let (mut registry, factory) = registry(vec![binding("out", 0)]).unwrap();
        let result = factory.subscribe_with_close_boundary(
            &WhepScope::Output("out".into()),
            GENERATION,
            Arc::new(AtomicBool::new(false)),
            || registry.close(),
        );
        assert!(matches!(result, Err(SubscribeError::ProducerEnded)));
        assert_eq!(factory.slots_in_use(), 0);
        registry.pump(Instant::now());
        assert_eq!(registry.active_peers(), 0);
        assert!(registry.commands.try_recv().is_err());
        registry.close();
        assert_eq!(factory.slots_in_use(), 0);
    }

    #[test]

    fn opened_descriptor_preserves_cadence_independent_of_timestamp_scale() {
        let encoder = multiview_ffmpeg::VideoEncoder::new(&multiview_ffmpeg::VideoEncodeTarget {
            codec_name: "mpeg2video".into(),
            width: 64,
            height: 48,
            format: ffmpeg::format::Pixel::YUV420P,
            time_base: Rational::new(1, 25),
            bit_rate: 500_000,
            gop: 12,
            cuda_device: None,
            color: None,
        })
        .expect("opened encoder");
        let params = StreamCodecParameters::from_encoder(&encoder);
        let descriptor = VideoDescriptor::from_opened(
            &params,
            Rational::new(1, 90_000),
            crate::rendition_workers::ReorderBound::NoReorder,
            Rational::new(30_000, 1_001),
        )
        .expect("video descriptor");
        assert_eq!(descriptor.time_base, Rational::new(1, 90_000));
        assert_eq!(descriptor.cadence, Rational::new(30_000, 1_001));
        assert_eq!(descriptor.bitrate_bps, params.opened_bit_rate());
        assert_eq!(descriptor.bitrate_bps, Some(500_000));
    }

    /// Review F1: alignment is published for any output index (a run with
    /// more than 64 outputs never offers an unaligned follower).
    #[test]
    fn alignment_is_published_for_any_output_index() {
        let (registry, factory) = OutputWindowRegistry::bare(Vec::new(), 1);
        for index in [0, 63, 64, 65, 1_000] {
            assert!(factory.is_aligned(index));
            registry.set_aligned(index, false);
            assert!(!factory.is_aligned(index), "{index}");
        }
        registry.set_aligned(64, true);
        assert!(factory.is_aligned(64));
        assert!(!factory.is_aligned(65) && !factory.is_aligned(1_000) && !factory.is_aligned(0));
        registry.set_aligned(65, false);
        assert_eq!(factory.unaligned.load().as_ref(), &vec![0, 63, 65, 1_000]);
    }

    pub(crate) fn binding(id: &str, index: usize) -> EffectiveBinding {
        EffectiveBinding {
            program_id: "program".into(),
            bus_id: "program".into(),
            output_id: id.into(),
            output_index: index,
            config_generation: GENERATION,
            video: VideoDescriptor {
                codec: "avc1.640028".into(),
                codec_id: "H264".into(),
                coded_width: 1920,
                coded_height: 1080,
                config: Some(vec![1, 2, 3]),
                time_base: Rational::new(1, 25),
                cadence: Rational::new(25, 1),
                bitrate_bps: Some(2_000_000),
                framing: NalFraming::AnnexB,
                recovery: Some(RecoveryGate::StrictRap {
                    codec: CodecKind::H264,
                    framing: NalFraming::AnnexB,
                }),
                reorder: crate::rendition_workers::ReorderBound::NoReorder,
            },
            audio: vec![AudioDescriptor {
                track: "program".into(),
                kind: StreamKind::Audio,
                codec: "mp4a.40.2".into(),
                bitrate_bps: None,
                sample_rate: 48_000,
                channels: 2,
                config: Some(vec![0x12, 0x10]),
                time_base: Rational::new(1, 48_000),
                language: None,
                title: None,
                carried: true,
            }],
            dependencies: vec![
                Dependency {
                    kind: DependencyKind::Source,
                    id: "camera-a".into(),
                },
                Dependency {
                    kind: DependencyKind::Program,
                    id: "program".into(),
                },
            ],
        }
    }
    /// One real encoder emission: an independent payload allocation, exactly
    /// what `encode-once-mux-many` fans out. `payload()` pointers prove sharing.
    fn encoded(pts: i64, key: bool) -> Arc<EncodedPacket> {
        let mut raw = Packet::copy(&[0, 0, 0, 1, 0x65, 0x88, 0x11, 0x22, 0x33]);
        if key {
            raw.set_flags(Flags::KEY);
        }
        raw.set_pts(Some(pts));
        raw.set_dts(Some(pts));
        Arc::new(EncodedPacket::from_packet(raw))
    }
    fn audio_packet(pts: i64) -> Arc<EncodedPacket> {
        let mut raw = Packet::copy(&[0x21, 0x10, 0x55]);
        raw.set_pts(Some(pts));
        raw.set_dts(Some(pts));
        Arc::new(EncodedPacket::with_kind(raw, StreamKind::Audio))
    }
    fn window_of(packets: &[Arc<EncodedPacket>]) -> Vec<EncodedPacket> {
        packets
            .iter()
            .map(|packet| packet.clone_shared_ref().unwrap())
            .collect()
    }
    fn pointer(packet: &EncodedPacket) -> usize {
        packet.payload().unwrap().as_ptr().addr()
    }

    #[test]
    fn pending_attach_checks_full_authorized_binding_after_publication() {
        let old = binding("auth", 0);
        let generation = old.config_generation;
        let (mut registry, factory) = OutputWindowRegistry::bare(vec![old.clone()], generation);
        let sub = factory
            .subscribe(&WhepScope::Output("auth".into()), generation)
            .unwrap();
        let mut replacement = old;
        replacement.dependencies.push(Dependency {
            kind: DependencyKind::Source,
            id: "new-private-source".into(),
        });
        factory.publish_effective(vec![replacement], generation);
        registry.pump(Instant::now());
        assert!(matches!(
            sub.try_recv_window(),
            Err(SubscribeError::ProducerEnded)
        ));
    }

    #[test]
    fn resolve_uses_opened_descriptors_and_refuses_unencoded_scopes() {
        let (registry, factory) = registry(vec![binding("out", 0)]).unwrap();
        let snapshot = factory.resolve(&WhepScope::Output("out".into())).unwrap();
        assert_eq!(
            snapshot.source_dependencies().collect::<Vec<_>>(),
            vec!["camera-a"]
        );
        // Effective == opened: the descriptor is the encoder's own snapshot, so
        // there is no pending desired configuration to substitute.
        assert_eq!(snapshot.video.codec, "avc1.640028");
        assert_eq!(snapshot.video.config.as_deref(), Some([1, 2, 3].as_slice()));
        assert_eq!(snapshot.video.time_base, Rational::new(1, 25));
        assert_eq!(
            snapshot
                .audio_for(StreamKind::Audio)
                .map(|a| a.track.as_str()),
            Some("program")
        );
        assert_eq!(snapshot.config_generation, 7);
        // Resolution allocates no demand and no peer slot.
        assert_eq!(factory.slots_in_use(), 0);
        // Program/input previews have no independent encoded key: typed refusal,
        // never a hidden encoder.
        for scope in [WhepScope::Program, WhepScope::Input("camera-a".into())] {
            assert!(matches!(
                factory.subscribe(&scope, 7),
                Err(SubscribeError::UnsupportedScope)
            ));
            assert!(matches!(
                factory.resolve(&scope),
                Err(SubscribeError::UnsupportedScope)
            ));
        }
        assert!(matches!(
            factory.resolve(&WhepScope::Output("absent".into())),
            Err(SubscribeError::Unavailable)
        ));
        assert_eq!(factory.slots_in_use(), 0);
        assert_eq!(registry.active_peers(), 0);
    }

    #[test]
    fn three_outputs_two_encodes_share_payload_and_slow_peer_cannot_backpressure() {
        // Two opened video encodes fan out to three outputs: 0 and 1 select the
        // first encode, 2 selects the second. Those are the only media
        // allocations the whole path may ever reference.
        let source_a = encoded(0, true);
        let source_audio = audio_packet(0);
        let source_b = encoded(0, true);
        let mut bindings: Vec<_> = (0..3).map(|i| binding(["a", "b", "c"][i], i)).collect();
        bindings[2].video.codec = "avc1.640029".into();
        let (mut registry, factory) = registry(bindings).unwrap();
        let subs: Vec<_> = (0..3)
            .map(|i| {
                factory
                    .subscribe(&WhepScope::Output(["a", "b", "c"][i].into()), 7)
                    .unwrap()
            })
            .collect();
        let now = Instant::now();
        let span = Duration::from_millis(40);
        for index in 0..3 {
            let first = if index == 2 { &source_b } else { &source_a };
            registry.offer_complete(
                index,
                7,
                &window_of(&[Arc::clone(first), Arc::clone(&source_audio)]),
                span,
                now,
            );
        }
        let expected = [pointer(&source_a), pointer(&source_a), pointer(&source_b)];
        let mut delivered = std::collections::BTreeSet::new();
        for (index, sub) in subs.iter().enumerate() {
            let window = sub.try_recv_window().unwrap().unwrap();
            assert_eq!(window.config_generation, 7);
            assert_eq!(window.media_span, span);
            let packets = window.clone_window().unwrap();
            assert_eq!(packets.len(), 2);
            assert_eq!(pointer(&packets[0]), expected[index]);
            assert_eq!(pointer(&packets[1]), pointer(&source_audio));
            delivered.insert(pointer(&packets[0]));
            // The clone retains real transport ownership: the lease is still
            // charged while the copies live.
            assert!(registry.retained().1 > 0);
            drop(packets);
        }
        // Three outputs fanned the SAME two encoder allocations: exactly one
        // media buffer per encode, never one per viewer.
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered, [pointer(&source_a), pointer(&source_b)].into());
        // The slow peer (index 2) stops draining. Its own handoff and queue fill;
        // the producer must still return promptly and its siblings keep serving.
        let mut siblings = 0;
        let mut peak_retained = 0;
        // Offer well past the 2 s admission age: the stalled peer's own queued
        // windows expire and are flushed as whole-window losses, while its
        // siblings keep consuming every window at cadence.
        for tick in 1..60 {
            for index in 0..3 {
                let first = if index == 2 { &source_b } else { &source_a };
                registry.offer_complete(
                    index,
                    7,
                    &window_of(&[Arc::clone(first), Arc::clone(&source_audio)]),
                    span,
                    now + Duration::from_millis(40 * tick),
                );
            }
            sibling_drain(&subs[0], &mut siblings);
            sibling_drain(&subs[1], &mut siblings);
            // Bounded memory: retention is a function of the per-peer queue caps,
            // never of how many windows the producer has offered.
            peak_retained = peak_retained.max(registry.retained().1);
            assert!(peak_retained <= MAX_PEERS * multiview_output::batch::MAX_QUEUE_BYTES);
        }
        assert!(peak_retained > 0, "retention must be live, not vacuous");
        assert!(
            registry.rejected_windows() > 0,
            "stalled peer must lose its own whole windows once they expire"
        );
        assert!(siblings >= 2, "sibling transports must keep receiving");
        assert_eq!(
            registry.active_peers(),
            3,
            "the stalled peer is not global failure"
        );
        // The stalled peer still holds a complete, bounded window it never read.
        assert!(subs[2].try_recv_window().unwrap().is_some());
    }

    fn drain(sub: &Subscription) -> usize {
        let mut delivered = 0;
        while let Ok(Some(window)) = sub.try_recv_window() {
            delivered += 1;
            drop(window);
        }
        delivered
    }

    #[test]
    fn quiet_producer_tail_is_pumped_once_the_transport_drains() {
        // Deterministic repro of the quiet-tail stall: windows are admitted while
        // the transport reads none (its 2-deep handoff fills, the rest stay
        // queued), then the producer goes QUIET. Every admitted window must still
        // reach the transport on later output ticks — no indefinite `pending`.
        let (mut registry, factory) = registry(vec![binding("out", 0)]).unwrap();
        let sub = factory
            .subscribe(&WhepScope::Output("out".into()), GENERATION)
            .unwrap();
        let source = encoded(0, true);
        let span = Duration::from_millis(40);
        let now = Instant::now();
        for tick in 0..4 {
            registry.offer_complete(
                0,
                GENERATION,
                &window_of(&[Arc::clone(&source)]),
                span,
                now + Duration::from_millis(40 * tick),
            );
        }
        let mut delivered = 0;
        for tick in 4..12 {
            registry.pump(now + Duration::from_millis(40 * tick));
            delivered += drain(&sub);
        }
        assert_eq!(
            delivered, 4,
            "every admitted window must reach the transport after the producer goes quiet"
        );
        assert_eq!(registry.rejected_windows(), 0);
        assert_eq!(registry.retained(), (0, 0));
    }

    #[test]
    fn recoverable_loss_is_not_a_terminal_revocation() {
        let (mut registry, factory) = registry(vec![binding("out", 0)]).unwrap();
        let sub = factory
            .subscribe(&WhepScope::Output("out".into()), GENERATION)
            .unwrap();
        let source = encoded(0, true);
        let span = Duration::from_millis(40);
        let now = Instant::now();
        // The transport never drains: once its admitted windows exceed the age
        // bound they are flushed as ITS OWN whole-window loss.
        for tick in 0..80 {
            registry.offer_complete(
                0,
                GENERATION,
                &window_of(&[Arc::clone(&source)]),
                span,
                now + Duration::from_millis(40 * tick),
            );
        }
        let later = now + Duration::from_millis(40 * 80);
        registry.pump(later);
        assert!(
            registry.rejected_windows() > 0,
            "aged-out queued windows must be an explicit loss"
        );
        assert!(
            !sub.is_revoked(),
            "a recoverable loss must not revoke the subscription"
        );
        assert_eq!(factory.slots_in_use(), 1);
        assert!(drain(&sub) >= 1, "in-flight leases stay readable");
        // Empty the handoff completely (a stale in-flight lease may still be
        // pending) before asserting on the fresh window alone.
        registry.pump(later);
        let _ = drain(&sub);
        // A later, fresh RAP window is still admitted and delivered: the peer was
        // never terminally revoked by its own loss.
        registry.offer_complete(
            0,
            GENERATION,
            &window_of(&[Arc::clone(&source)]),
            span,
            later,
        );
        registry.pump(later);
        assert!(
            drain(&sub) >= 1,
            "delivery resumes after a recoverable loss"
        );
        assert_eq!(registry.active_peers(), 1);
    }

    fn sibling_drain(sub: &Subscription, delivered: &mut usize) {
        while let Ok(Some(window)) = sub.try_recv_window() {
            *delivered += 1;
            drop(window);
        }
    }

    #[test]
    fn attach_and_detach_reuse_the_same_encodes_and_release_ownership() {
        let source = encoded(0, true);
        let source_audio = audio_packet(0);
        let (mut registry, factory) = registry(vec![binding("a", 0), binding("b", 1)]).unwrap();
        let a = factory
            .subscribe(&WhepScope::Output("a".into()), 7)
            .unwrap();
        let b = factory
            .subscribe(&WhepScope::Output("b".into()), 7)
            .unwrap();
        let now = Instant::now();
        let span = Duration::from_millis(40);
        let window = window_of(&[Arc::clone(&source), Arc::clone(&source_audio)]);
        registry.offer_complete(0, 7, &window, span, now);
        registry.offer_complete(1, 7, &window, span, now);
        let first = a
            .try_recv_window()
            .unwrap()
            .unwrap()
            .clone_window()
            .unwrap();
        assert_eq!(pointer(&first[0]), pointer(&source));
        drop(first);
        // Detach one peer: RAII revoke + reconcile drops its peer and closes the
        // queue; the byte reservation returns to zero for that peer.
        b.revoke();
        assert_eq!(factory.slots_in_use(), 1);
        drop(b);
        registry.reconcile();
        assert_eq!(registry.active_peers(), 1);
        let window = window_of(&[Arc::clone(&source), Arc::clone(&source_audio)]);
        registry.offer_complete(0, 7, &window, span, now);
        registry.offer_complete(1, 7, &window, span, now);
        let second = a
            .try_recv_window()
            .unwrap()
            .unwrap()
            .clone_window()
            .unwrap();
        // Same two media allocations; no new encode, no new payload buffer.
        assert_eq!(pointer(&second[0]), pointer(&source));
        assert_eq!(pointer(&second[1]), pointer(&source_audio));
        drop(second);
        while a.try_recv_window().unwrap().is_some() {}
        assert_eq!(registry.retained(), (0, 0));
        // A fresh attach reuses the same opened rendition.
        let c = factory
            .subscribe(&WhepScope::Output("b".into()), 7)
            .unwrap();
        registry.reconcile();
        assert_eq!(registry.active_peers(), 2);
        registry.offer_complete(1, 7, &window, span, now);
        let third = c
            .try_recv_window()
            .unwrap()
            .unwrap()
            .clone_window()
            .unwrap();
        assert_eq!(pointer(&third[0]), pointer(&source));
        drop(third);
        drop(a);
        drop(c);
        assert_eq!(factory.slots_in_use(), 0);
    }

    #[test]
    fn cap_and_raii_release_are_per_peer_and_do_not_touch_effective_outputs() {
        let (mut registry, factory) = registry(vec![binding("a", 0), binding("b", 1)]).unwrap();
        let mut peers = Vec::new();
        for _ in 0..MAX_PEERS {
            peers.push(
                factory
                    .subscribe(&WhepScope::Output("a".into()), 7)
                    .unwrap(),
            );
        }
        assert!(matches!(
            factory.subscribe(&WhepScope::Output("a".into()), 7),
            Err(SubscribeError::Capacity)
        ));
        assert_eq!(factory.slots_in_use(), MAX_PEERS);
        let released = peers.pop().unwrap();
        // Dropping the subscription is the RAII release: exactly one slot.
        drop(released);
        assert_eq!(factory.slots_in_use(), MAX_PEERS - 1);
        let new_peer = factory
            .subscribe(&WhepScope::Output("b".into()), 7)
            .unwrap();
        registry.reconcile();
        assert_eq!(registry.active_peers(), MAX_PEERS);
        assert_eq!(new_peer.binding.output_id, "b");
        assert_eq!(registry.effective.load().effective.len(), 2);
    }

    #[test]
    fn config_generation_mismatch_is_refused_without_enqueue() {
        let source = encoded(0, true);
        let (mut registry, factory) = registry(vec![binding("out", 0)]).unwrap();
        assert!(matches!(
            factory.subscribe(&WhepScope::Output("out".into()), 8),
            Err(SubscribeError::StaleGeneration)
        ));
        assert_eq!(factory.slots_in_use(), 0);
        let sub = factory
            .subscribe(&WhepScope::Output("out".into()), 7)
            .unwrap();
        let now = Instant::now();
        let span = Duration::from_millis(40);
        // A newer generation's window is not the admitted one: nothing enqueues.
        registry.offer_complete(0, 8, &window_of(&[Arc::clone(&source)]), span, now);
        assert!(sub.try_recv_window().unwrap().is_none());
        assert_eq!(registry.rejected_windows(), 0);
        assert_eq!(registry.retained(), (0, 0));
        registry.offer_complete(0, 7, &window_of(&[Arc::clone(&source)]), span, now);
        assert!(sub.try_recv_window().unwrap().is_some());
    }

    #[test]
    fn external_fence_is_observed_read_only_and_own_revoke_never_writes_it() {
        let (mut registry, factory) =
            registry(vec![binding("a", 0), binding("b", 1), binding("c", 2)]).unwrap();
        // The transport owns each token; only its own revoke path may publish it.
        let fence = Arc::new(AtomicBool::new(false));
        let own_token = Arc::new(AtomicBool::new(false));
        let a = factory
            .subscribe_with_revocation(&WhepScope::Output("a".into()), 7, Arc::clone(&fence))
            .unwrap();
        let b = factory
            .subscribe(&WhepScope::Output("b".into()), 7)
            .unwrap();
        let c = factory
            .subscribe_with_revocation(&WhepScope::Output("c".into()), 7, Arc::clone(&own_token))
            .unwrap();
        assert_eq!(factory.slots_in_use(), 3);
        let source = encoded(0, true);
        let now = Instant::now();
        let span = Duration::from_millis(40);
        for index in 0..3 {
            registry.offer_complete(index, 7, &window_of(&[Arc::clone(&source)]), span, now);
        }
        let held = a.try_recv_window().unwrap().unwrap();
        assert!(held.permit.is_current());
        assert!(c.try_recv_window().unwrap().is_some());
        assert!(b.try_recv_window().unwrap().is_some());
        // Registry-side revoke: stops this peer and releases exactly its slot,
        // but never writes the transport's token — a bare store would strand the
        // transport fence's own cancellation waiters.
        let c_handle = c.revoke_handle();
        c_handle.revoke();
        assert!(c_handle.is_own_revoked());
        assert!(c_handle.is_revoked());
        assert!(
            !own_token.load(Ordering::Acquire),
            "the registry must never write the transport fence"
        );
        assert_eq!(factory.slots_in_use(), 2);
        registry.reconcile();
        assert_eq!(registry.active_peers(), 2);
        registry.offer_complete(2, 7, &window_of(&[Arc::clone(&source)]), span, now);
        assert!(matches!(
            c.try_recv_window(),
            Err(SubscribeError::ProducerEnded)
        ));
        // The transport publishes its own cancellation (its own path wakes its
        // waiters): only its peer stops enqueueing, the untouched peer continues.
        fence.store(true, Ordering::Release);
        assert!(a.is_revoked());
        registry.reconcile();
        assert_eq!(registry.active_peers(), 1);
        registry.offer_complete(0, 7, &window_of(&[Arc::clone(&source)]), span, now);
        assert!(matches!(
            a.try_recv_window(),
            Err(SubscribeError::ProducerEnded)
        ));
        registry.offer_complete(1, 7, &window_of(&[Arc::clone(&source)]), span, now);
        assert!(b.try_recv_window().unwrap().is_some());
        // External cancellation does not steal the transport's slot; the RAII
        // drop of the subscription releases it.
        assert_eq!(factory.slots_in_use(), 2);
        drop(a);
        assert_eq!(factory.slots_in_use(), 1);
        // The in-flight window still owns its payload through the clone path.
        let cloned = held.clone_window().unwrap();
        assert_eq!(pointer(&cloned[0]), pointer(&source));
        drop(cloned);
        drop(held);
        drop(b);
        drop(c);
        assert_eq!(factory.slots_in_use(), 0);
        registry.reconcile();
        assert_eq!(registry.active_peers(), 0);
        assert_eq!(registry.retained(), (0, 0));
    }

    struct Spy {
        offers: Vec<(usize, usize, usize)>,
        finished: bool,
        pumps: usize,
    }
    impl WindowDelivery for Spy {
        fn offer_window(
            &mut self,
            output_index: usize,
            _generation: u64,
            packets: Vec<EncodedPacket>,
            _media_span: Duration,
            _now: Instant,
        ) -> Result<(), multiview_output::batch::EmissionError> {
            self.offers.push((
                output_index,
                packets.len(),
                packets.first().map_or(0, pointer),
            ));
            Ok(())
        }
        fn report_loss(&mut self, _output_index: usize, _reason: OfferError) {}
        fn mark_discontinuity(&mut self, _output_index: usize, _reason: OfferError) {}
        fn take_discontinuity(
            &mut self,
            _output_index: usize,
        ) -> Option<multiview_output::batch::Discontinuity> {
            None
        }
        fn generation(&self, _output_index: usize) -> u64 {
            0
        }
        fn statuses(&self) -> Vec<crate::binding_delivery::BindingStatus> {
            Vec::new()
        }
        fn pump(&mut self, _now: Instant) {
            self.pumps += 1;
        }
        fn finish(&mut self) {
            self.finished = true;
        }
        fn abort(&mut self) {
            self.finished = true;
        }
    }

    #[test]
    fn physical_encoded_work_counts_only_real_video_payloads_and_retires() {
        let (tap, mut factory) = OutputWindowTap::new(
            Spy {
                offers: Vec::new(),
                finished: false,
                pumps: 0,
            },
            vec![],
            GENERATION,
        );
        let mut tap = tap.with_physical_bindings(2).observe_physical(
            &mut factory,
            &[None, Some("real".into()), Some("virtual".into())],
        );
        let reader = factory.clone();
        let now = Instant::now();
        let span = Duration::from_millis(40);
        for i in 0..3 {
            tap.offer_window(i, 1, window_of(&[audio_packet(0)]), span, now)
                .unwrap();
        }
        assert!(reader.encoded_video().is_empty());
        let key = encoded(1, true);
        for i in 0..3 {
            tap.offer_window(
                i,
                1,
                window_of(&[key.clone(), audio_packet(2), encoded(2, false)]),
                span,
                now,
            )
            .unwrap();
        }
        tap.offer_window(1, 1, window_of(&[encoded(3, false)]), span, now)
            .unwrap();
        let work = reader.encoded_video();
        assert_eq!(work.len(), 1);
        let video = &work["real"];
        assert_eq!(
            (video.windows, video.packets, video.bytes, video.keyframes),
            (2, 3, 27, 1)
        );
        assert_eq!(tap.delivery.offers.len(), 5);
        assert_eq!(tap.delivery.offers[3].2, pointer(&key));
        tap.end_output(1);
        assert!(reader.encoded_video().is_empty());
    }

    fn assert_actual_metadata_forwarding() {
        // Exercise the actual no-extradata libx264 open/encode path, not a
        // desired codec token or an independently fabricated parameter record.
        let options = multiview_ffmpeg::CodecOptions::from_pairs(&[
            ("preset", "ultrafast"),
            ("tune", "zerolatency"),
        ])
        .unwrap();
        let mut encoder = multiview_ffmpeg::VideoEncoder::new_with_options(
            &multiview_ffmpeg::VideoEncodeTarget {
                codec_name: "libx264".into(),
                width: 64,
                height: 64,
                format: ffmpeg::format::Pixel::YUV420P,
                time_base: Rational::new(1, 25),
                bit_rate: 100_000,
                gop: 25,
                cuda_device: None,
                color: None,
            },
            &options,
        )
        .expect("actual libx264 opens");
        let params = StreamCodecParameters::from_encoder(&encoder);
        assert!(params.codec_config_bytes().is_none());
        let mut frame = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::YUV420P, 64, 64);
        for plane in 0..3 {
            frame.data_mut(plane).fill(128);
        }
        frame.set_pts(Some(0));
        encoder.send_frame(&frame).unwrap();
        let source = EncodedPacket::from_packet(
            encoder
                .receive_packet()
                .unwrap()
                .expect("actual emitted IDR"),
        );
        let mut pending = binding("live", 0);
        pending.video = VideoDescriptor::from_opened(
            &params,
            Rational::new(1, 25),
            crate::rendition_workers::ReorderBound::NoReorder,
            Rational::new(25, 1),
        )
        .unwrap();
        let (mut actual, live) = OutputWindowTap::new(
            Spy {
                offers: Vec::new(),
                finished: false,
                pumps: 0,
            },
            vec![pending],
            GENERATION,
        );
        assert!(matches!(
            live.resolve(&WhepScope::Output("live".into())),
            Err(SubscribeError::Unavailable)
        ));
        actual
            .offer_window(
                0,
                1,
                vec![source.clone_shared_ref().unwrap()],
                Duration::from_millis(40),
                Instant::now(),
            )
            .unwrap();
        let metadata = live
            .resolve(&WhepScope::Output("live".into()))
            .expect("actual metadata ready");
        assert!(metadata.video.codec.starts_with("avc1."));
        assert!(
            multiview_ffmpeg::codec_metadata::AvcDecoderConfig::from_extradata(
                metadata.video.config.as_ref().unwrap()
            )
            .is_some()
        );
        assert_eq!(metadata.video.framing, NalFraming::AnnexB);
        assert_eq!(metadata.config_generation, GENERATION);
        assert_eq!(actual.delivery.offers[0].2, pointer(&source));
        let subscribed = live
            .subscribe(&WhepScope::Output("live".into()), GENERATION)
            .unwrap();
        actual
            .offer_window(
                0,
                1,
                vec![source.clone_shared_ref().unwrap()],
                Duration::from_millis(40),
                Instant::now(),
            )
            .unwrap();
        let received = subscribed.try_recv_window().unwrap().unwrap();
        assert_eq!(pointer(&received.permit.packets()[0]), pointer(&source));
    }

    /// An HEVC production rendition (opened without global headers) becomes
    /// subscribable once its first emitted IDR yields VPS/SPS/PPS: `hvc1` codec
    /// string, `hvcC` record, strict HEVC recovery. Before that it is not
    /// resolvable, never mis-described.
    #[test]
    fn hevc_binding_is_published_from_its_first_emitted_idr() {
        let mut pending = binding("hevc", 0);
        pending.video.codec = "HEVC".into();
        pending.video.codec_id = "HEVC".into();
        pending.video.config = None;
        pending.video.recovery = Some(RecoveryGate::StrictRap {
            codec: CodecKind::Hevc,
            framing: NalFraming::AnnexB,
        });
        let (mut tap, live) = OutputWindowTap::new(
            Spy {
                offers: Vec::new(),
                finished: false,
                pumps: 0,
            },
            vec![pending],
            GENERATION,
        );
        let scope = WhepScope::Output("hevc".into());
        assert!(matches!(
            live.resolve(&scope),
            Err(SubscribeError::Unavailable)
        ));
        let mut raw = Packet::copy(include_bytes!(
            "../../multiview-ffmpeg/test-fixtures/codec-metadata/libx265-64x64-idr.h265"
        ));
        raw.set_flags(Flags::KEY);
        raw.set_pts(Some(0));
        raw.set_dts(Some(0));
        tap.offer_window(
            0,
            1,
            vec![EncodedPacket::from_packet(raw)],
            Duration::from_millis(40),
            Instant::now(),
        )
        .unwrap();
        let published = live.resolve(&scope).expect("HEVC metadata ready");
        assert_eq!(published.video.codec, "hvc1.1.6.L30.90");
        assert!(
            multiview_ffmpeg::codec_metadata::HevcDecoderConfig::from_extradata(
                published.video.config.as_ref().unwrap()
            )
            .is_some()
        );
        assert_eq!(
            published.video.recovery,
            Some(RecoveryGate::StrictRap {
                codec: CodecKind::Hevc,
                framing: NalFraming::AnnexB,
            })
        );
    }

    /// A registry-only binding (a codec alternative) reaches its subscribers
    /// and never the physical delivery: no sink, no physical admission, no
    /// physical loss accounting.
    #[test]
    fn an_unaligned_follower_is_marked_and_its_subscribers_end_others_untouched() {
        let (tap, live) = OutputWindowTap::new(
            Spy {
                offers: Vec::new(),
                finished: false,
                pumps: 0,
            },
            vec![binding("cast", 0), binding("cast@hevc", 1)],
            GENERATION,
        );
        let mut tap = tap.with_physical_bindings(1);
        let parent = live
            .subscribe(&WhepScope::Output("cast".into()), GENERATION)
            .unwrap();
        let follower = live
            .subscribe(&WhepScope::Output("cast@hevc".into()), GENERATION)
            .unwrap();
        // Attach both (the registry drains its commands at a window).
        tap.offer_window(
            0,
            1,
            vec![encoded(0, true).clone_shared_ref().unwrap()],
            Duration::from_millis(40),
            Instant::now(),
        )
        .unwrap();
        // Unaligned, inside the grace: marked, subscribers kept.
        tap.follower_alignment(1, false, false);
        assert!(!live.is_aligned(1) && live.is_aligned(0));
        assert!(follower.try_recv_window().is_ok(), "kept inside the grace");
        // Past the grace: the follower's subscribers end; the parent's stay.
        tap.follower_alignment(1, false, true);
        tap.offer_window(
            0,
            1,
            vec![encoded(1, true).clone_shared_ref().unwrap()],
            Duration::from_millis(40),
            Instant::now(),
        )
        .unwrap();
        assert!(
            matches!(
                follower.try_recv_window(),
                Err(SubscribeError::ProducerEnded)
            ),
            "the follower subscription ended definitely"
        );
        assert!(
            parent.try_recv_window().is_ok(),
            "the parent's subscriber is untouched"
        );
        // Aligned again: offered again to new attachments.
        tap.follower_alignment(1, true, false);
        assert!(live.is_aligned(1));
    }

    #[test]
    fn registry_only_bindings_never_reach_the_physical_delivery() {
        let (tap, live) = OutputWindowTap::new(
            Spy {
                offers: Vec::new(),
                finished: false,
                pumps: 0,
            },
            vec![binding("cast", 0), binding("cast@hevc", 1)],
            GENERATION,
        );
        let mut tap = tap.with_physical_bindings(1);
        let subscribed = live
            .subscribe(&WhepScope::Output("cast@hevc".into()), GENERATION)
            .unwrap();
        let window = encoded(0, true);
        tap.offer_window(
            1,
            1,
            vec![window.clone_shared_ref().unwrap()],
            Duration::from_millis(40),
            Instant::now(),
        )
        .unwrap();
        tap.report_loss(1, OfferError::ProducerLoss);
        assert!(tap.delivery.offers.is_empty(), "never physical");
        assert_eq!(tap.generation(1), 0);
        assert!(tap.take_discontinuity(1).is_none());
        let received = subscribed.try_recv_window().unwrap().unwrap();
        assert_eq!(pointer(&received.permit.packets()[0]), pointer(&window));
        tap.offer_window(
            0,
            1,
            vec![window.clone_shared_ref().unwrap()],
            Duration::from_millis(40),
            Instant::now(),
        )
        .unwrap();
        assert_eq!(
            tap.delivery.offers.len(),
            1,
            "the physical binding still is"
        );
    }

    #[test]
    fn tap_forwards_the_same_window_and_ends_subscriptions_on_finish() {
        assert_actual_metadata_forwarding();
        let mut invalid = binding("invalid", 0);
        invalid.video.config = None;
        invalid.video.codec = "H264".into();
        let (mut bounded, unavailable) = OutputWindowTap::new(
            Spy {
                offers: Vec::new(),
                finished: false,
                pumps: 0,
            },
            vec![invalid],
            GENERATION,
        );
        bounded.pump(Instant::now());
        assert_eq!(bounded.delivery.pumps, 1);
        for _ in 0..40 {
            bounded
                .offer_window(
                    0,
                    1,
                    vec![encoded(0, true).clone_shared_ref().unwrap()],
                    Duration::from_millis(40),
                    Instant::now(),
                )
                .unwrap();
        }
        assert_eq!(
            bounded.delivery.offers.len(),
            40,
            "invalid metadata never blocks physical output"
        );
        assert!(
            bounded.pending_metadata.is_empty(),
            "initial inspection expires after 32 windows"
        );
        assert!(unavailable.admitted().is_empty());
        assert!(matches!(
            unavailable.resolve(&WhepScope::Output("invalid".into())),
            Err(SubscribeError::Unavailable)
        ));

        let source = encoded(0, true);
        let (mut tap, factory) = OutputWindowTap::new(
            Spy {
                offers: Vec::new(),
                finished: false,
                pumps: 0,
            },
            vec![binding("out", 0)],
            GENERATION,
        );
        let sub = factory
            .subscribe(&WhepScope::Output("out".into()), 7)
            .unwrap();
        let assembled = window_of(&[Arc::clone(&source)]);
        tap.offer_window(0, 1, assembled, Duration::from_millis(40), Instant::now())
            .unwrap();
        // The physical path saw the same payload allocation the subscriber got.
        assert_eq!(tap.delivery.offers.len(), 1);
        assert_eq!(tap.delivery.offers[0].2, pointer(&source));
        let mirrored = sub.try_recv_window().unwrap().unwrap();
        assert_eq!(pointer(&mirrored.permit.packets()[0]), pointer(&source));
        drop(mirrored);
        tap.finish();
        assert!(tap.delivery.finished);
        assert_eq!(tap.registry().active_peers(), 0);
        assert!(matches!(
            sub.try_recv_window(),
            Err(SubscribeError::ProducerEnded)
        ));
    }
}
