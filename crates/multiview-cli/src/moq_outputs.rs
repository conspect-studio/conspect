//! Shared encoded-window conversion, off the production clock. No encoder or synthetic feed.
/// The real `AuthorizedFeedFactory` over the production output-window registry.
pub(crate) mod factory;
/// Effective decoder metadata and pre-demand authorization.
pub mod metadata;

use bytes::Bytes;
use multiview_ffmpeg::packet::{EncodedPacket, StreamKind};
use multiview_moq::{av::AvWindow, Packet, Window};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

/// Exact encoder timebase, not floating-point frame rate.
#[derive(Clone, Copy)]
pub struct Timebase {
    /// Numerator in seconds.
    pub numerator: u32,
    /// Denominator in seconds.
    pub denominator: u32,
}
/// Immutable stream mapping obtained from the effective binding, not desired config.
#[derive(Clone)]
pub struct TrackMapping {
    /// Video encoder timebase.
    pub video: Timebase,
    /// Main mixed audio track name and timebase, if selected.
    pub mixed_audio: Option<(String, Timebase)>,
    /// Selected discrete audio identities and encoder timebases.
    pub discrete_audio: BTreeMap<u16, (String, Timebase)>,
}
/// Whole-window conversion rejects before any packet reaches the transport.
#[derive(Debug, PartialEq, Eq)]
pub enum ConversionError {
    /// The effective binding changed.
    Generation,
    /// The window exceeds bounded count, bytes or collection span.
    Budget,
    /// Missing, negative, reordered or unsupported timestamps.
    Timestamp,
    /// Empty payload or unconfigured elementary stream.
    Stream,
}
struct RetainedPacket<P> {
    packet: EncodedPacket,
    // Retain the actual whole-window BatchLease through every nonempty downstream
    // Bytes view. Empty slices retain no media and may discard their owner.
    _permit: Arc<P>,
}
impl<P> AsRef<[u8]> for RetainedPacket<P> {
    fn as_ref(&self) -> &[u8] {
        self.packet.payload().unwrap_or_default()
    }
}
fn micros(pts: i64, base: Timebase) -> Result<u64, ConversionError> {
    if pts < 0 || base.numerator == 0 || base.denominator == 0 {
        return Err(ConversionError::Timestamp);
    }
    let scaled = i128::from(pts) * i128::from(base.numerator) * 1_000_000;
    let micros = u64::try_from(scaled / i128::from(base.denominator))
        .map_err(|_| ConversionError::Timestamp)?;
    // MoQ timestamps use QUIC variable integers, whose maximum is 2^62 - 1.
    // Reject before returning an admitted window, not later in transport framing.
    if micros > (1_u64 << 62) - 1 {
        return Err(ConversionError::Timestamp);
    }
    Ok(micros)
}

struct AvcCopyBudget {
    used: std::sync::atomic::AtomicUsize,
    limit: usize,
}
impl AvcCopyBudget {
    const fn new(limit: usize) -> Self {
        Self {
            used: std::sync::atomic::AtomicUsize::new(0),
            limit,
        }
    }
    fn reserve(&'static self, bytes: usize) -> Result<AvcCopyCharge, ConversionError> {
        let mut used = self.used.load(std::sync::atomic::Ordering::Acquire);
        loop {
            let next = used
                .checked_add(bytes)
                .filter(|total| *total <= self.limit)
                .ok_or(ConversionError::Budget)?;
            match self.used.compare_exchange_weak(
                used,
                next,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(current) => used = current,
            }
        }
        Ok(AvcCopyCharge {
            budget: self,
            bytes,
        })
    }
}
static AVC_COPY_BUDGET: AvcCopyBudget = AvcCopyBudget::new(64 * 1024 * 1024);
struct AvcCopyCharge {
    budget: &'static AvcCopyBudget,
    bytes: usize,
}
impl Drop for AvcCopyCharge {
    fn drop(&mut self) {
        self.budget
            .used
            .fetch_sub(self.bytes, std::sync::atomic::Ordering::AcqRel);
    }
}

/// A transport-owned copy. It deliberately does NOT retain its source bytes or
/// the `BatchLease`: the transport's own group cache keeps published frames for
/// its full `max_age`, and an output carrying several discrete audio tracks
/// (~47 AAC packets/s each) would otherwise pin more packets than the peer
/// admission queue may reserve, turning every cached second into `Occupied`
/// whole-GOP loss. Memory stays bounded by the global copy budget instead.
struct Framed {
    data: Vec<u8>,
    _charge: Charge,
}
/// What a copy is charged to: the shared process budget directly (tests), or
/// its window's single quota reservation, shared by every copy of the window.
// The charges are held for their Drop refunds only.
#[allow(dead_code)]
enum Charge {
    Shared(AvcCopyCharge),
    Window(Arc<QuotaCharge>),
}
fn charge(
    bytes: usize,
    budget: &'static AvcCopyBudget,
    window: Option<&Arc<QuotaCharge>>,
) -> Result<Charge, ConversionError> {
    match window {
        Some(window) => Ok(Charge::Window(Arc::clone(window))),
        None => budget.reserve(bytes).map(Charge::Shared),
    }
}
impl AsRef<[u8]> for Framed {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Convert an Annex-B H.264 access unit to the four-byte NAL lengths required
/// by an avcC `WebCodecs` description. This copies framing, never encodes media.
/// The copy owns its bytes: it retains neither its source nor the `BatchLease`.
#[cfg(test)]
pub(crate) fn avcc_access_unit(source: Bytes) -> Result<Bytes, ConversionError> {
    avcc_access_unit_with_budget(source, &AVC_COPY_BUDGET, None)
}
#[cfg(test)]
fn avcc_access_unit_with_budget(
    source: Bytes,
    budget: &'static AvcCopyBudget,
    window: Option<&Arc<QuotaCharge>>,
) -> Result<Bytes, ConversionError> {
    length_prefixed_access_unit(source, multiview_ffmpeg::CodecKind::H264, budget, window)
}

/// Annex-B → four-byte NAL lengths for H.264 (`avcC`) or HEVC (`hvcC`): the
/// sample framing both `WebCodecs` descriptions require.
fn length_prefixed_access_unit(
    source: Bytes,
    codec: multiview_ffmpeg::CodecKind,
    budget: &'static AvcCopyBudget,
    window: Option<&Arc<QuotaCharge>>,
) -> Result<Bytes, ConversionError> {
    fn start(bytes: &[u8], at: usize) -> Option<usize> {
        if bytes.get(at..at + 4) == Some(&[0, 0, 0, 1]) {
            Some(4)
        } else if bytes.get(at..at + 3) == Some(&[0, 0, 1]) {
            Some(3)
        } else {
            None
        }
    }
    if source.len() > 4 * 1024 * 1024 {
        return Err(ConversionError::Budget);
    }
    let mut cursor = 0;
    let mut units = Vec::new();
    while cursor < source.len() {
        let prefix = start(&source, cursor).ok_or(ConversionError::Stream)?;
        let begin = cursor + prefix;
        let mut end = begin;
        while end < source.len() && start(&source, end).is_none() {
            end += 1;
        }
        let mut nal_end = end;
        while nal_end > begin && source.get(nal_end - 1) == Some(&0) {
            nal_end -= 1;
        }
        let header = *source.get(begin).ok_or(ConversionError::Stream)?;
        let valid = match codec {
            multiview_ffmpeg::CodecKind::H264 => (1..=23).contains(&(header & 0x1f)),
            // Two-byte header: type 0..=40 (VCL, parameter sets, SEI, AUD),
            // single layer, temporal id present.
            multiview_ffmpeg::CodecKind::Hevc => {
                let second = *source.get(begin + 1).ok_or(ConversionError::Stream)?;
                (header >> 1) & 0x3f <= 40
                    && (header & 1) == 0
                    && second & 0xf8 == 0
                    && second & 7 != 0
            }
            _ => false,
        };
        if nal_end == begin || units.len() >= 512 || header & 0x80 != 0 || !valid {
            return Err(ConversionError::Stream);
        }
        units.push((begin, nal_end));
        cursor = end;
    }
    if units.is_empty() {
        return Err(ConversionError::Stream);
    }
    let size = units
        .iter()
        .try_fold(0usize, |size, (begin, end)| {
            size.checked_add(4 + end - begin)
        })
        .ok_or(ConversionError::Budget)?;
    if size > 4 * 1024 * 1024 {
        return Err(ConversionError::Budget);
    }
    let charge = charge(size, budget, window)?;
    let mut data = Vec::new();
    data.try_reserve_exact(size)
        .map_err(|_| ConversionError::Budget)?;
    for (begin, end) in units {
        data.extend_from_slice(
            &u32::try_from(end - begin)
                .map_err(|_| ConversionError::Budget)?
                .to_be_bytes(),
        );
        data.extend_from_slice(source.get(begin..end).ok_or(ConversionError::Stream)?);
    }
    drop(source);
    Ok(Bytes::from_owner(Framed {
        data,
        _charge: charge,
    }))
}

/// Copy one payload verbatim into a transport-owned, budget-charged buffer.
fn owned_copy(
    source: Bytes,
    budget: &'static AvcCopyBudget,
    window: Option<&Arc<QuotaCharge>>,
) -> Result<Bytes, ConversionError> {
    if source.is_empty() || source.len() > 4 * 1024 * 1024 {
        return Err(ConversionError::Budget);
    }
    let charge = charge(source.len(), budget, window)?;
    let mut data = Vec::new();
    data.try_reserve_exact(source.len())
        .map_err(|_| ConversionError::Budget)?;
    data.extend_from_slice(&source);
    drop(source);
    Ok(Bytes::from_owner(Framed {
        data,
        _charge: charge,
    }))
}

/// Copies one subscription may keep alive at once (in the transport's group
/// cache, up to its max age), matching the transport's own per-subscription
/// retention.
pub(crate) const PEER_COPY_BYTES: usize = 8 * 1024 * 1024;
/// Copies all subscriptions of one output may keep alive together.
pub(crate) const OUTPUT_COPY_BYTES: usize = 32 * 1024 * 1024;
/// Copies every output may always keep alive, whatever the others hold: the
/// first bytes of each output are never charged to the shared process budget,
/// so busy outputs can fill that budget without starving any other output
/// (the desk preview included). It holds at least the largest whole window
/// (see [`window_bound`]), so a floor charge is always a publishable window.
pub(crate) const OUTPUT_FLOOR_BYTES: usize = 8 * 1024 * 1024;

/// The bytes one output's subscriptions keep alive. Its first
/// [`OUTPUT_FLOOR_BYTES`] are guaranteed; the rest compete for the shared
/// process budget. Process memory stays bounded: the shared budget plus one
/// floor per configured output.
#[derive(Clone, Default)]
pub struct OutputCopies(Arc<std::sync::atomic::AtomicUsize>);
impl OutputCopies {
    /// An output with nothing retained yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[cfg(test)]
    fn retained_bytes(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// One output reservation; refunds exactly what it charged when dropped.
struct OutputCharge {
    output: OutputCopies,
    bytes: usize,
    shared: Option<AvcCopyCharge>,
}
impl Drop for OutputCharge {
    fn drop(&mut self) {
        self.output
            .0
            .fetch_sub(self.bytes, std::sync::atomic::Ordering::AcqRel);
    }
}

/// One subscription's copy quota: its own share and its output's.
#[derive(Clone)]
pub(crate) struct CopyQuota {
    peer: multiview_moq::allocation::AllocationBudget,
    output: OutputCopies,
    shared: &'static AvcCopyBudget,
}

/// Everything one copy holds: its subscription share and its output share.
struct QuotaCharge {
    _peer: multiview_moq::allocation::Reservation,
    _output: OutputCharge,
}

impl CopyQuota {
    /// A subscription of the output owning `output`.
    pub(crate) fn for_output(output: &OutputCopies) -> Self {
        Self::sharing(output, &AVC_COPY_BUDGET)
    }
    fn sharing(output: &OutputCopies, shared: &'static AvcCopyBudget) -> Self {
        #[allow(clippy::expect_used)] // A nonzero constant limit cannot be refused.
        Self {
            peer: multiview_moq::allocation::AllocationBudget::new(PEER_COPY_BYTES)
                .expect("nonzero quota"),
            output: output.clone(),
            shared,
        }
    }
    fn reserve(&self, bytes: usize) -> Result<QuotaCharge, ConversionError> {
        use std::sync::atomic::Ordering;
        let peer = self
            .peer
            .reserve(bytes)
            .map_err(|_| ConversionError::Budget)?;
        let counter = &self.output.0;
        let mut before = counter.load(Ordering::Acquire);
        loop {
            let next = before
                .checked_add(bytes)
                .filter(|sum| *sum <= OUTPUT_COPY_BYTES)
                .ok_or(ConversionError::Budget)?;
            match counter.compare_exchange_weak(before, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(current) => before = current,
            }
        }
        // Charged first: a refused shared charge refunds the output by drop.
        let mut output = OutputCharge {
            output: self.output.clone(),
            bytes,
            shared: None,
        };
        let beyond_floor = bytes.saturating_sub(OUTPUT_FLOOR_BYTES.saturating_sub(before));
        if beyond_floor > 0 {
            output.shared = Some(self.shared.reserve(beyond_floor)?);
        }
        Ok(QuotaCharge {
            _peer: peer,
            _output: output,
        })
    }
    #[cfg(test)]
    fn retained(&self) -> (usize, usize) {
        (self.peer.retained_bytes(), self.output.retained_bytes())
    }
}

/// Hand the transport its own copy of every payload: Annex-B H.264 is reframed
/// to avcC (a copy it needs anyway), everything else is copied verbatim. The
/// window then retains no `BatchLease`, so the peer queue's reservation is
/// released as soon as the window is published, however long the transport's
/// group cache keeps the frames.
///
/// # Errors
/// Malformed Annex-B framing is [`ConversionError::Stream`]; an exhausted copy
/// budget is [`ConversionError::Budget`].
pub(crate) fn frame_avcc(
    window: &mut AvWindow,
    recovery: multiview_output::batch::RecoveryGate,
    quota: &CopyQuota,
) -> Result<(), ConversionError> {
    let annex_b = match recovery {
        multiview_output::batch::RecoveryGate::StrictRap {
            codec: codec @ (multiview_ffmpeg::CodecKind::H264 | multiview_ffmpeg::CodecKind::Hevc),
            framing: multiview_ffmpeg::NalFraming::AnnexB,
        } => Some(codec),
        _ => None,
    };
    // One reservation for the whole window, before any copy: the window is
    // published whole or not at all, so its charge is too.
    let bound = window_bound(window)?;
    let charge = Arc::new(quota.reserve(bound)?);
    for packet in &mut window.video.packets {
        let source = std::mem::take(&mut packet.payload);
        packet.payload = if let Some(codec) = annex_b {
            length_prefixed_access_unit(source, codec, &AVC_COPY_BUDGET, Some(&charge))?
        } else {
            owned_copy(source, &AVC_COPY_BUDGET, Some(&charge))?
        };
    }
    for packets in window.audio.values_mut() {
        for packet in packets {
            packet.payload = owned_copy(
                std::mem::take(&mut packet.payload),
                &AVC_COPY_BUDGET,
                Some(&charge),
            )?;
        }
    }
    Ok(())
}

/// The most bytes a window's copies can take. Reframing replaces each start
/// code (at least three bytes, plus a one-byte NAL header) with a four-byte
/// length, so it grows a payload by at most a quarter. `convert_window`
/// admits at most 4 MiB per window, so the bound stays under
/// [`OUTPUT_FLOOR_BYTES`].
fn window_bound(window: &AvWindow) -> Result<usize, ConversionError> {
    window
        .video
        .packets
        .iter()
        .chain(window.audio.values().flatten())
        .try_fold(0usize, |sum, packet| {
            let len = packet.payload.len();
            sum.checked_add(len)?.checked_add(len / 4 + 4)
        })
        .ok_or(ConversionError::Budget)
}

/// Consume an admitted `DeliveryWindow` payload and retain its real `BatchLease`.
/// The caller moves `DeliveryWindow.packets` and supplies its one shared permit;
/// it must not reconstruct a window from an independently accepted packet prefix.
/// `verified_rap` must inspect codec initialization and framing, never only a key flag.
/// Nonempty payload clones/slices retain the packet and permit. An empty `Bytes`
/// slice retains no media and is not required to retain either owner. Empty input
/// packets are rejected; no sentinel bytes are inserted into encoded media.
///
/// # Errors
/// Rejects the complete window for generation, stream, timestamp or budget mismatch.
#[allow(clippy::too_many_arguments, clippy::needless_pass_by_value)] // Consume ownership so rejection releases the caller's permit.
pub fn convert_window<P: Send + Sync + 'static>(
    packets: Vec<EncodedPacket>,
    permit: Arc<P>,
    generation: u64,
    expected_generation: u64,
    media_span: Duration,
    mapping: &TrackMapping,
    verified_rap: impl Fn(&EncodedPacket) -> bool,
) -> Result<AvWindow, ConversionError> {
    if generation != expected_generation {
        return Err(ConversionError::Generation);
    }
    if packets.is_empty() || packets.len() > 512 || media_span > Duration::from_millis(250) {
        return Err(ConversionError::Budget);
    }
    let mut total = 0usize;
    // Validate the entire batch before retaining or publishing any payload.
    let mut metadata = Vec::with_capacity(packets.len());
    for packet in &packets {
        total = total
            .checked_add(packet.len())
            .ok_or(ConversionError::Budget)?;
        if total > 4 * 1024 * 1024 || packet.is_empty() {
            return Err(ConversionError::Budget);
        }
        let (track, base) = match packet.kind() {
            StreamKind::Video => (None, mapping.video),
            StreamKind::Audio => {
                let (name, base) = mapping
                    .mixed_audio
                    .as_ref()
                    .ok_or(ConversionError::Stream)?;
                (Some(name.clone()), *base)
            }
            StreamKind::AudioTrack(id) => {
                let (name, base) = mapping
                    .discrete_audio
                    .get(&id)
                    .ok_or(ConversionError::Stream)?;
                (Some(name.clone()), *base)
            }
            _ => return Err(ConversionError::Stream),
        };
        let pts = packet.pts().ok_or(ConversionError::Timestamp)?;
        // Current hang mapping carries presentation timestamps only. Refuse B-frame
        // decode-order streams rather than silently publish a corrupt dependency chain.
        if packet.dts().is_some_and(|dts| dts != pts) {
            return Err(ConversionError::Timestamp);
        }
        metadata.push((track, micros(pts, base)?, verified_rap(packet)));
    }
    let mut audio = BTreeMap::new();
    for (name, _) in mapping
        .mixed_audio
        .iter()
        .chain(mapping.discrete_audio.values())
    {
        if audio.insert(name.clone(), Vec::new()).is_some() {
            return Err(ConversionError::Stream);
        }
    }
    let mut video = Vec::new();
    for (packet, (track, pts_us, rap)) in packets.into_iter().zip(metadata) {
        let packet = Packet {
            payload: Bytes::from_owner(RetainedPacket {
                packet,
                _permit: permit.clone(),
            }),
            pts_us,
            verified_rap: rap,
        };
        match track {
            None => video.push(packet),
            Some(name) => audio
                .get_mut(&name)
                .ok_or(ConversionError::Stream)?
                .push(packet),
        }
    }
    let start = video.first().ok_or(ConversionError::Stream)?.pts_us;
    for packets in std::iter::once(&video).chain(audio.values()) {
        let mut previous = None;
        for packet in packets {
            if previous.is_some_and(|pts| packet.pts_us <= pts)
                || packet.pts_us < start
                || packet.pts_us - start > 2_000_000
            {
                return Err(ConversionError::Timestamp);
            }
            previous = Some(packet.pts_us);
        }
    }
    Ok(AvWindow {
        video: Window {
            generation,
            packets: video,
        },
        audio,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Permit(Arc<AtomicUsize>);
    impl Drop for Permit {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn packet(kind: StreamKind, pts: i64) -> EncodedPacket {
        let mut packet = ffmpeg_next::Packet::copy(&[0, 0, 0, 1, 0x65, 0x88]);
        packet.set_pts(Some(pts));
        packet.set_dts(Some(pts));
        EncodedPacket::with_kind(packet, kind)
    }
    fn mapping() -> TrackMapping {
        TrackMapping {
            video: Timebase {
                numerator: 1,
                denominator: 25,
            },
            mixed_audio: Some((
                "audio".into(),
                Timebase {
                    numerator: 1,
                    denominator: 48000,
                },
            )),
            discrete_audio: BTreeMap::new(),
        }
    }
    #[test]
    fn empty_view_does_not_pin_copy_allocation_or_budget() {
        static BUDGET: AvcCopyBudget = AvcCopyBudget::new(6);
        let framed =
            avcc_access_unit_with_budget(Bytes::from_static(&[0, 0, 1, 0x65, 0x88]), &BUDGET, None)
                .unwrap();
        let empty = framed.slice(0..0);
        assert_eq!(BUDGET.used.load(std::sync::atomic::Ordering::Acquire), 6);
        drop(framed);
        assert!(empty.is_empty());
        assert_eq!(BUDGET.used.load(std::sync::atomic::Ordering::Acquire), 0);
        drop(empty);
        assert_eq!(BUDGET.used.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[test]
    fn copied_framing_budget_refunds_only_after_final_clone_and_rejects_before_allocation() {
        static BUDGET: AvcCopyBudget = AvcCopyBudget::new(6);
        let source = Bytes::from_static(&[0, 0, 1, 0x65, 0x88]);
        let framed = avcc_access_unit_with_budget(source.clone(), &BUDGET, None).unwrap();
        assert_eq!(BUDGET.used.load(std::sync::atomic::Ordering::Acquire), 6);
        assert!(matches!(
            avcc_access_unit_with_budget(source.clone(), &BUDGET, None),
            Err(ConversionError::Budget)
        ));
        let slice = framed.slice(4..6);
        let clone = framed.clone();
        drop(framed);
        drop(clone);
        assert_eq!(BUDGET.used.load(std::sync::atomic::Ordering::Acquire), 6);
        drop(slice);
        assert_eq!(BUDGET.used.load(std::sync::atomic::Ordering::Acquire), 0);
        drop(avcc_access_unit_with_budget(source, &BUDGET, None).unwrap());
        assert_eq!(BUDGET.used.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[test]
    fn avcc_framing_converts_mixed_start_codes_and_retains_copy_charge() {
        let source = Bytes::from_static(&[
            0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 1, 0x65, 0x88,
        ]);
        let framed = avcc_access_unit(source).unwrap();
        assert_eq!(
            &framed[..],
            &[0, 0, 0, 2, 0x67, 0x42, 0, 0, 0, 2, 0x68, 0xce, 0, 0, 0, 2, 0x65, 0x88]
        );
        let retained = framed.slice(4..6);
        assert!(
            AVC_COPY_BUDGET
                .used
                .load(std::sync::atomic::Ordering::Acquire)
                >= framed.len()
        );
        drop(framed);
        assert_eq!(&retained[..], &[0x67, 0x42]);
        drop(retained);
        assert_eq!(
            &avcc_access_unit(Bytes::from_static(&[0, 0, 1, 0x41, 0x99])).unwrap()[..],
            &[0, 0, 0, 2, 0x41, 0x99]
        );
        for malformed in [
            &[][..],
            &[0, 0, 1][..],
            &[0x65, 0x88][..],
            &[0, 0, 1, 0][..],
            &[0, 0, 1, 0x80][..],
        ] {
            assert!(avcc_access_unit(Bytes::copy_from_slice(malformed)).is_err());
        }
    }

    #[test]
    fn retains_shared_payload_and_permit_until_last_transport_clone() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let permit = Arc::new(Permit(dropped.clone()));
        let source = packet(StreamKind::Video, 1);
        let pointer = source.payload().expect("payload").as_ptr();
        let result = convert_window(
            vec![source, packet(StreamKind::Audio, 1920)],
            permit,
            7,
            7,
            Duration::from_millis(40),
            &mapping(),
            |_| true,
        )
        .expect("valid window");
        assert_eq!(result.video.packets[0].payload.as_ptr(), pointer);
        assert_eq!(result.video.packets[0].pts_us, 40000);
        assert_eq!(result.audio["audio"][0].pts_us, 40000);
        let retained = result.video.packets[0].payload.clone();
        drop(result);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        drop(retained);
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
    /// The transport's group cache keeps published frames for its whole max age;
    /// framed payloads must not hold the admission lease for that long, or a
    /// multi-audio output exhausts the peer queue's packet reservation.
    #[test]
    fn framed_window_releases_the_lease_while_transport_keeps_payloads() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut window = convert_window(
            vec![packet(StreamKind::Video, 0), packet(StreamKind::Audio, 0)],
            Arc::new(Permit(dropped.clone())),
            1,
            1,
            Duration::ZERO,
            &mapping(),
            |_| true,
        )
        .expect("window");
        frame_avcc(
            &mut window,
            multiview_output::batch::RecoveryGate::StrictRap {
                codec: multiview_ffmpeg::CodecKind::H264,
                framing: multiview_ffmpeg::NalFraming::AnnexB,
            },
            &CopyQuota::for_output(&OutputCopies::new()),
        )
        .expect("framed");
        let video = window.video.packets[0].payload.clone();
        let audio = window.audio["audio"][0].payload.clone();
        drop(window);
        assert_eq!(dropped.load(Ordering::SeqCst), 1, "lease released");
        assert_eq!(&video[..], &[0, 0, 0, 2, 0x65, 0x88]);
        assert_eq!(&audio[..], &[0, 0, 0, 1, 0x65, 0x88]);
    }
    /// Busy outputs together can fill the shared copy budget, yet every other
    /// output still frames whole windows (video and audio) from its floor; no
    /// subscription or output exceeds its own cap.
    #[test]
    fn busy_outputs_cannot_starve_another_output() {
        static SHARED: AvcCopyBudget = AvcCopyBudget::new(64 * 1024 * 1024);
        let gate = multiview_output::batch::RecoveryGate::StrictRap {
            codec: multiview_ffmpeg::CodecKind::H264,
            framing: multiview_ffmpeg::NalFraming::AnnexB,
        };
        let frame = |pts: i64, quota: &CopyQuota| {
            let mut data = vec![0, 0, 1, 0x65];
            data.resize(1024 * 1024, 0x88);
            let mut video = ffmpeg_next::Packet::copy(&data);
            video.set_pts(Some(pts));
            video.set_dts(Some(pts));
            let mut window = convert_window(
                vec![
                    EncodedPacket::with_kind(video, StreamKind::Video),
                    packet(StreamKind::Audio, pts * 1920),
                    packet(StreamKind::Audio, pts * 1920 + 1024),
                ],
                Arc::new(()),
                1,
                1,
                Duration::ZERO,
                &mapping(),
                |_| true,
            )
            .expect("window");
            frame_avcc(&mut window, gate, quota).map(|()| window)
        };
        let shared_before = AVC_COPY_BUDGET
            .used
            .load(std::sync::atomic::Ordering::Acquire);
        let busy: Vec<OutputCopies> = (0..4).map(|_| OutputCopies::new()).collect();
        let viewers: Vec<CopyQuota> = busy
            .iter()
            .flat_map(|output| (0..4).map(move |_| CopyQuota::sharing(output, &SHARED)))
            .collect();
        let mut kept = Vec::new();
        let mut refused = 0;
        for (pts, viewer) in (0..).zip(viewers.iter().cycle().take(160)) {
            match frame(pts, viewer) {
                Ok(window) => kept.push(window),
                Err(error) => {
                    assert_eq!(error, ConversionError::Budget);
                    refused += 1;
                }
            }
        }
        assert!(refused > 0, "busy outputs reached their caps");
        assert!(
            SHARED.reserve(OUTPUT_FLOOR_BYTES).is_err(),
            "the shared budget has no room for another output"
        );
        assert!(busy.iter().all(|o| o.retained_bytes() <= OUTPUT_COPY_BYTES));
        assert!(viewers.iter().all(|v| v.retained().0 <= PEER_COPY_BYTES));
        let desk = CopyQuota::sharing(&OutputCopies::new(), &SHARED);
        let published: Vec<_> = (0..4)
            .map(|pts| frame(1000 + pts, &desk).expect("a whole window from the floor"))
            .collect();
        assert!(published.iter().all(|w| w.audio["audio"].len() == 2));
        drop((kept, published));
        assert!(busy.iter().all(|o| o.retained_bytes() == 0));
        assert_eq!(desk.retained(), (0, 0));
        assert_eq!(
            AVC_COPY_BUDGET
                .used
                .load(std::sync::atomic::Ordering::Acquire),
            shared_before
        );
    }
    /// HEVC Annex-B (two-byte NAL headers) is reframed to the four-byte
    /// lengths an `hvcC` description requires; AVC rules never accept it.
    #[test]
    fn hevc_annex_b_is_length_prefixed() {
        static BUDGET: AvcCopyBudget = AvcCopyBudget::new(1024);
        // VPS (32), IDR_N_LP (20), with three- and four-byte start codes.
        let source = Bytes::from_static(&[0, 0, 0, 1, 0x40, 0x01, 0x0c, 0, 0, 1, 0x28, 0x01, 0xaf]);
        let framed = length_prefixed_access_unit(
            source.clone(),
            multiview_ffmpeg::CodecKind::Hevc,
            &BUDGET,
            None,
        )
        .expect("HEVC NAL units");
        assert_eq!(
            &framed[..],
            &[0, 0, 0, 3, 0x40, 0x01, 0x0c, 0, 0, 0, 3, 0x28, 0x01, 0xaf]
        );
        drop(framed);
        // A layer id or a missing temporal id is not a single-layer HEVC NAL.
        for bad in [&[0, 0, 1, 0x40, 0x09][..], &[0, 0, 1, 0x40, 0x00][..]] {
            assert!(length_prefixed_access_unit(
                Bytes::from_static(bad),
                multiview_ffmpeg::CodecKind::Hevc,
                &BUDGET,
                None
            )
            .is_err());
        }
    }
    #[test]
    fn wire_timestamp_boundary_and_overflow_release_whole_permit() {
        let mut tracks = mapping();
        tracks.video = Timebase {
            numerator: 1,
            denominator: 1_000_000,
        };
        let maximum = (1_i64 << 62) - 1;
        let accepted = convert_window(
            vec![packet(StreamKind::Video, maximum)],
            Arc::new(()),
            1,
            1,
            Duration::ZERO,
            &tracks,
            |_| true,
        )
        .expect("maximum varint");
        assert_eq!(
            accepted.video.packets[0].pts_us,
            u64::try_from(maximum).expect("positive")
        );
        let dropped = Arc::new(AtomicUsize::new(0));
        let rejected = convert_window(
            vec![
                packet(StreamKind::Video, maximum),
                packet(StreamKind::Video, maximum + 1),
            ],
            Arc::new(Permit(dropped.clone())),
            1,
            1,
            Duration::ZERO,
            &tracks,
            |_| true,
        );
        assert!(matches!(rejected, Err(ConversionError::Timestamp)));
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn nonempty_slice_retains_media_but_empty_slice_does_not() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let window = convert_window(
            vec![packet(StreamKind::Video, 0)],
            Arc::new(Permit(dropped.clone())),
            1,
            1,
            Duration::ZERO,
            &mapping(),
            |_| true,
        )
        .expect("window");
        let nonempty = window.video.packets[0].payload.slice(1..2);
        let empty = window.video.packets[0].payload.slice(0..0);
        drop(window);
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        drop(nonempty);
        assert!(empty.is_empty());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn rejects_invalid_mapping_and_window_budgets() {
        let mut duplicate = mapping();
        duplicate
            .discrete_audio
            .insert(1, ("audio".into(), duplicate.video));
        let mut zero = mapping();
        zero.video.denominator = 0;
        for (tracks, packets, span, expected) in [
            (
                duplicate,
                vec![packet(StreamKind::Video, 0)],
                Duration::ZERO,
                ConversionError::Stream,
            ),
            (
                zero,
                vec![packet(StreamKind::Video, 0)],
                Duration::ZERO,
                ConversionError::Timestamp,
            ),
            (
                mapping(),
                (0..513).map(|pts| packet(StreamKind::Video, pts)).collect(),
                Duration::ZERO,
                ConversionError::Budget,
            ),
            (
                mapping(),
                vec![packet(StreamKind::Video, 0)],
                Duration::from_millis(251),
                ConversionError::Budget,
            ),
            (
                mapping(),
                vec![EncodedPacket::from_packet(ffmpeg_next::Packet::copy(
                    &vec![1; 4 * 1024 * 1024 + 1],
                ))],
                Duration::ZERO,
                ConversionError::Budget,
            ),
            (
                mapping(),
                vec![EncodedPacket::from_packet(ffmpeg_next::Packet::empty())],
                Duration::ZERO,
                ConversionError::Budget,
            ),
        ] {
            let dropped = Arc::new(AtomicUsize::new(0));
            let result = convert_window(
                packets,
                Arc::new(Permit(dropped.clone())),
                1,
                1,
                span,
                &tracks,
                |_| true,
            );
            assert!(matches!(result, Err(error) if error == expected));
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
        }
    }
    #[test]
    fn preserves_empty_tracks_and_rejects_reordered_timestamps() {
        let mut tracks = mapping();
        tracks.discrete_audio.insert(
            2,
            (
                "aux".into(),
                Timebase {
                    numerator: 1,
                    denominator: 48000,
                },
            ),
        );
        let result = convert_window(
            vec![packet(StreamKind::Video, 0)],
            Arc::new(()),
            1,
            1,
            Duration::ZERO,
            &tracks,
            |_| true,
        )
        .expect("window");
        assert!(result.audio["audio"].is_empty());
        assert!(result.audio["aux"].is_empty());
        let invalid = convert_window(
            vec![packet(StreamKind::Video, 1), packet(StreamKind::Video, 0)],
            Arc::new(()),
            1,
            1,
            Duration::ZERO,
            &tracks,
            |_| true,
        );
        assert!(matches!(invalid, Err(ConversionError::Timestamp)));
        let mut reordered = ffmpeg_next::Packet::copy(&[1]);
        reordered.set_pts(Some(2));
        reordered.set_dts(Some(1));
        let invalid = convert_window(
            vec![EncodedPacket::from_packet(reordered)],
            Arc::new(()),
            1,
            1,
            Duration::ZERO,
            &tracks,
            |_| true,
        );
        assert!(matches!(invalid, Err(ConversionError::Timestamp)));
    }
    #[test]
    fn rejects_generation_unknown_track_and_negative_pts_atomically() {
        for (kind, pts, generation, expected) in [
            (StreamKind::Video, 0, 2, ConversionError::Generation),
            (StreamKind::AudioTrack(9), 0, 1, ConversionError::Stream),
            (StreamKind::Video, -1, 1, ConversionError::Timestamp),
        ] {
            let dropped = Arc::new(AtomicUsize::new(0));
            let result = convert_window(
                vec![packet(kind, pts)],
                Arc::new(Permit(dropped.clone())),
                generation,
                1,
                Duration::ZERO,
                &mapping(),
                |_| false,
            );
            assert!(matches!(result,Err(error) if error==expected));
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
        }
    }
}
