//! The `MoQ` ingest drive loop (docs/architecture/moq-ingest.md).
//!
//! One loop per `moq` source, on its ingest thread. It waits for the hub to
//! hand over a publisher whose catalog was accepted, then pops units from the
//! publisher's bounded ring and decodes them:
//!
//! * video: H.264 → NV12, shown **upright and contained** in the tile
//!   ([`UprightFit`]: catalog rotation applied, aspect kept, black bars, never
//!   stretched or cropped). A coded-size change mid-session (an encoder
//!   restart) refits from the next keyframe. A picture over the size cap,
//!   a rate over the cap or a decode error drops, resyncs at the next
//!   keyframe and reports a degradation; only a sustained rate far past the
//!   cap (hostile) ends the session.
//! * renditions follow catalog updates: video may leave (heat, battery, the
//!   camera taken by another app) while audio continues, and come back later
//!   in the same session.
//! * audio: Opus or AAC-LC → 48 kHz stereo PCM → the source's `AudioStore`
//!   at the rebased frame index.
//!
//! It only writes lock-free stores and never waits on the network: the ring
//! is drop-oldest and polled (invariants #1/#10). When the publisher goes, the
//! tile rides last-good → `NO_SIGNAL` and the loop waits for the next one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_audio::store::AudioStore;
use multiview_compositor::pipeline::{CanvasColor, Nv12Image};
use multiview_core::time::Rational;
use multiview_framestore::TileStore;
use multiview_moq::ingest::{
    AudioCodec, Degradation, EndReason, IngestHub, IngestPublisher, IngestUnit, Refusal, Tracks,
    UnitKind, VideoTrack,
};

use crate::pipeline::{own_colour, sleep_interruptible, TileScaler};
use crate::upright_fit::UprightFit;

fn installed() -> &'static std::sync::Mutex<Option<multiview_control::moq_publish::MoqIngest>> {
    static SLOT: std::sync::OnceLock<
        std::sync::Mutex<Option<multiview_control::moq_publish::MoqIngest>>,
    > = std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

/// Install the run's ingest wiring for the control plane's lease routes.
pub fn install(wiring: Option<multiview_control::moq_publish::MoqIngest>) {
    *installed()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = wiring;
}

/// The account seam the `MoQ` front door binds legs through. The door
/// starts before the control plane opens the account store; the control
/// plane installs the store here ([`install_account_grants`]).
#[must_use]
pub fn account_seam() -> Arc<multiview_control::moq_publish::DeferredPublishGrants> {
    static SEAM: std::sync::OnceLock<Arc<multiview_control::moq_publish::DeferredPublishGrants>> =
        std::sync::OnceLock::new();
    Arc::clone(SEAM.get_or_init(Arc::default))
}

/// Install the engine's account sessions as the ingest's account seam.
pub fn install_account_grants(grants: multiview_control::moq_publish::SharedPublishGrants) {
    account_seam().set(grants);
}

/// The installed ingest wiring, if any.
#[must_use]
pub fn installed_wiring() -> Option<multiview_control::moq_publish::MoqIngest> {
    installed()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// The static publish token of every `moq` source that declares one.
#[must_use]
pub fn source_tokens(
    config: &multiview_config::MultiviewConfig,
) -> std::collections::HashMap<String, String> {
    config
        .sources
        .iter()
        .filter_map(|source| match &source.kind {
            multiview_config::SourceKind::Moq {
                token: Some(token), ..
            } => Some((source.id.clone(), token.clone())),
            _ => None,
        })
        .collect()
}

/// `lead` in 48 kHz frames.
fn lead_frames(lead: Duration) -> i64 {
    i64::try_from(lead.as_micros().saturating_mul(48) / 1_000).unwrap_or(i64::MAX)
}

/// Microsecond media clock of the hang legacy container.
const MICROS: i64 = 1_000_000;

/// The bus frame (and its rate) where the sound of sender time `pts_us`
/// plays, if the source has sound now.
fn heard_at(
    drive: &MoqDrive<'_>,
    sound: Option<&mut AudioPath>,
    pts_us: i64,
) -> Option<(i64, u32)> {
    let (path, store) = (sound?, drive.audio?);
    // The bus may have started since the last block: cut the backlog now,
    // so the position is the one the bus plays.
    let _ = path.placer.follow_bus(store);
    path.placer
        .position_of(pts_us)
        .map(|frame| (frame, store.format().sample_rate()))
}

/// The source's lead as the operator set it.
fn lead_of(drive: &MoqDrive<'_>) -> Duration {
    drive
        .hub
        .map_or(multiview_moq::ingest::DEFAULT_LEAD, |hub| {
            hub.lead(drive.id)
        })
}

/// What a `moq` source's drive loop needs from its ingest plan.
pub struct MoqDrive<'a> {
    /// Source id (the broadcast name).
    pub id: &'a str,
    /// The ingest hub (`None`: nothing wired, the tile stays `NO_SIGNAL`).
    pub hub: Option<&'a IngestHub>,
    /// Where decoded audio goes (`None`: audio off).
    pub audio: Option<&'a AudioStore>,
    /// The tile store.
    pub store: &'a Arc<TileStore<Nv12Image>>,
    /// Tile size.
    pub tile_w: u32,
    /// Tile size.
    pub tile_h: u32,
    /// Output cadence (the normalizer's frame period).
    pub cadence: Rational,
    /// Source lifecycle generation.
    pub lifecycle: u64,
    /// The run's output-clock origin (published once the programme seeds):
    /// pictures are placed on the output tick their sound plays at. `None`
    /// (tools, unit tests): pictures wait the lead by wall time.
    pub output_origin: Option<&'a crate::timing_status::EpochAnchorSlot>,
}

/// Wait for publishers and ingest each until it goes or `stop` is raised.
pub fn drive_moq(drive: &MoqDrive<'_>, stop: &AtomicBool) {
    let Some(hub) = drive.hub else {
        tracing::warn!(source = %drive.id, "moq source has no ingest hub; tile degrades");
        return;
    };
    let mut session: u32 = 0;
    while !stop.load(Ordering::Acquire) {
        let Some(publisher) = hub.take_publisher(drive.id) else {
            sleep_interruptible(Duration::from_millis(50), stop);
            continue;
        };
        session = session.wrapping_add(1);
        tracing::info!(source = %drive.id, "moq publisher connected; ingesting");
        Session::new(drive, &publisher, session).run(stop);
        if stop.load(Ordering::Acquire) {
            // The rail stopped (unrouted, edited, shut down), not the
            // publisher: hand the live session back for the next start.
            hub.return_publisher(drive.id, publisher);
            break;
        }
        tracing::info!(source = %drive.id, "moq publisher gone; tile holds last-good → NO_SIGNAL");
    }
}

/// Frames counted per rate window.
const RATE_WINDOW: Duration = Duration::from_secs(2);
/// Over the cap by 25% in a window: pictures are thinned to the cap.
const RATE_SOFT_NUM: u32 = 5;
/// Flood line: 4× the cap sustained for [`RATE_HOSTILE_WINDOWS`] windows.
/// Past it the session sheds to keyframes only (never refused at runtime:
/// security review 4c), until a window is back under the line.
const RATE_HOSTILE_FACTOR: u32 = 4;

/// Consecutive flood windows before the session sheds to keyframes only.
const RATE_HOSTILE_WINDOWS: u32 = 3;

struct Session<'a> {
    drive: &'a MoqDrive<'a>,
    publisher: &'a IngestPublisher,
    /// The session number on this source (logs).
    number: u32,
    tracks_version: u64,
    tracks: Tracks,
    video: Option<VideoPath>,
    audio: Option<AudioPath>,
}

/// Compressed access units held before decode, at most (2 s at 60 fps:
/// a 1 s lead plus the ingest's reorder wait).
const HELD_UNITS: usize = 120;
/// Compressed bytes held before decode, at most (the ingest ring's own cap).
const HELD_BYTES: usize = multiview_moq::ingest::RING_BYTES;

/// One held access unit.
struct Held {
    unit: IngestUnit,
    /// Decode it on a fresh decoder (keyframe-only shedding).
    fresh: bool,
}

struct VideoPath {
    decoder: Option<multiview_ffmpeg::H264PacketDecoder>,
    /// avcC parameter sets as Annex-B, prepended to each `avc1` keyframe.
    parameter_sets: Option<Vec<u8>>,
    fit: UprightFit,
    scaler: Option<((u32, u32), TileScaler)>,
    normalizer: multiview_input::normalize::PtsNormalizer,
    /// Waiting for a keyframe (session start, a ring gap, or a degradation).
    gated: bool,
    rate_start: Instant,
    rate_frames: u32,
    /// Pictures shown in the current window (thinned to the cap).
    rate_shown: u32,
    hostile_windows: u32,
    /// Access units arrived in the current flood window (the flood line
    /// counts arrivals: while shedding, decoded pictures are few).
    arrivals: u32,
    arrivals_start: Instant,
    /// Flooding: only keyframes reach the decoder (bounded decode cost).
    keyframes_only: bool,
    /// Compressed access units waiting to be decoded (decode order).
    held: std::collections::VecDeque<Held>,
    held_bytes: usize,
    /// The next held unit restarts the normalizer (deltas were skipped).
    mark_next: bool,
    /// Decoded pictures waiting for their output tick.
    delayed: crate::live_av::PictureDelay,
    /// Where each picture goes on the output timeline (on its sound).
    placing: crate::live_av::PictureClock,
}

enum AudioDecoder {
    Opus(multiview_ffmpeg::OpusDecoder),
    Aac {
        decoder: multiview_ffmpeg::StreamAudioDecoder,
        channels: u16,
    },
}

struct AudioPath {
    decoder: AudioDecoder,
    placer: multiview_audio::live_place::LiveAudioPlacer,
}

impl<'a> Session<'a> {
    fn new(drive: &'a MoqDrive<'a>, publisher: &'a IngestPublisher, session: u32) -> Self {
        let mut session = Self {
            drive,
            publisher,
            number: session,
            tracks_version: 0,
            tracks: Tracks::default(),
            video: None,
            audio: None,
        };
        session.follow_tracks();
        session
    }

    /// Apply a catalog update: open, keep or close each path. A video track
    /// that leaves and comes back (or changes) starts gated on a keyframe;
    /// the tile rides last-good → `NO_SIGNAL` meanwhile, audio continues.
    fn follow_tracks(&mut self) {
        let version = self.publisher.tracks.version();
        if version == self.tracks_version {
            return;
        }
        self.tracks_version = version;
        let tracks = self.publisher.tracks.get();
        if tracks.video != self.tracks.video {
            self.video = tracks
                .video
                .as_ref()
                .map(|track| VideoPath::new(self.drive, track));
            tracing::info!(source = %self.drive.id, session = self.number, video = tracks.video.is_some(), "moq video rendition changed");
        }
        if tracks.audio != self.tracks.audio {
            self.audio = match (&tracks.audio, self.drive.audio) {
                (Some(track), Some(_)) => AudioPath::new(
                    track,
                    self.drive
                        .hub
                        .map_or(multiview_moq::ingest::DEFAULT_LEAD, |hub| {
                            hub.lead(self.drive.id)
                        }),
                )
                    .map_err(|err| {
                        tracing::warn!(source = %self.drive.id, error = %err, "moq audio decoder open failed");
                    })
                    .ok(),
                _ => None,
            };
        }
        self.tracks = tracks;
    }

    fn run(&mut self, stop: &AtomicBool) {
        let ring = &self.publisher.ring;
        while !stop.load(Ordering::Acquire) && !ring.is_ended() {
            self.follow_tracks();
            let lead = self.follow_lead();
            let delay = if self.audio.is_some() {
                lead
            } else {
                Duration::ZERO
            };
            let decode_at = self.decode_due();
            let next_due = self.video.as_mut().and_then(|video| {
                video.delayed.set_delay(delay);
                video
                    .delayed
                    .release(self.drive.store, self.drive.lifecycle)
            });
            let next_due = match (next_due, decode_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let Some(unit) = ring.pop() else {
                let idle = Duration::from_millis(5);
                let wait = next_due.map_or(idle, |due| {
                    due.saturating_duration_since(Instant::now()).min(idle)
                });
                sleep_interruptible(wait, stop);
                continue;
            };
            match unit.kind {
                UnitKind::Video => self.video(&unit),
                UnitKind::Audio => self.audio(&unit),
            }
            if self.publisher.fence.reason().is_some() {
                // Revoked, replaced or refused as hostile: stop decoding now;
                // the transport side closes the session.
                return;
            }
        }
        if !stop.load(Ordering::Acquire) {
            self.finish();
        }
    }

    /// The source's lead, as the operator set it (live). A change moves the
    /// sound and the pictures by the same amount at once: the placer shifts
    /// its timeline (raise: one marked hole of the difference; lower: the
    /// difference of unheard audio skipped) and pictures queued from now on
    /// wait the new delay.
    fn follow_lead(&mut self) -> Duration {
        let lead = self
            .drive
            .hub
            .map_or(multiview_moq::ingest::DEFAULT_LEAD, |hub| {
                hub.lead(self.drive.id)
            });
        if let Some(path) = self.audio.as_mut() {
            let frames = lead_frames(lead);
            if path.placer.clock().lead() != frames {
                let moved = path.placer.set_lead(frames);
                tracing::info!(
                    source = %self.drive.id,
                    lead_ms = lead.as_millis(),
                    moved_frames = moved,
                    "moq lead changed"
                );
            }
        }
        lead
    }

    /// The publisher ended: drain the decoder (its reorder buffer holds the
    /// last pictures) and show everything still waiting out the audio lead,
    /// so the tile holds the session's LAST picture, not one from ~100 ms
    /// before the end.
    fn finish(&mut self) {
        while self.decode_next() {}
        let Some(path) = self.video.as_mut() else {
            return;
        };
        if let Some(decoder) = path.decoder.as_mut() {
            if decoder.send_eof().is_ok() {
                let _ = path.drain(self.drive, self.publisher, self.audio.as_mut());
            }
        }
        path.delayed.flush(self.drive.store, self.drive.lifecycle);
    }

    fn refuse(&self, refusal: Refusal) {
        tracing::warn!(source = %self.drive.id, refusal = refusal.as_str(), "moq ingest refused");
        self.publisher.fence.fire(EndReason::Refused(refusal));
    }

    /// An arriving access unit: the arrival-side gates (keyframe gate,
    /// flood shedding, counters), then held compressed until shortly before
    /// its picture is due ([`Self::decode_due`]), so a long lead holds
    /// compressed bytes, not decoded pictures.
    fn video(&mut self, unit: &IngestUnit) {
        let Some(path) = self.video.as_mut() else {
            return;
        };
        if unit.discontinuity {
            path.gated = true;
        }
        path.count_arrival(self.drive, self.publisher.limits.max_fps);
        if (path.gated || path.keyframes_only) && !unit.keyframe {
            if path.keyframes_only {
                self.publisher
                    .status
                    .mark_degraded(Degradation::FrameRateTooHigh);
                // Deltas skipped: the next decodable picture is a keyframe.
                path.mark_next = true;
            }
            return;
        }
        path.gated = false;
        self.publisher.status.add_bytes(unit.data.len());
        if unit.keyframe {
            self.publisher.status.count_idr();
        }
        let mut unit = unit.clone();
        unit.discontinuity |= std::mem::take(&mut path.mark_next);
        path.held_bytes += unit.data.len();
        path.held.push_back(Held {
            unit,
            // Shedding: each keyframe stands alone (no stale references).
            fresh: path.keyframes_only,
        });
        // Bounded: past the cap the oldest is decoded now (never dropped
        // compressed, which would break the references after it).
        while self
            .video
            .as_ref()
            .is_some_and(|p| p.held.len() > HELD_UNITS || p.held_bytes > HELD_BYTES)
        {
            if !self.decode_next() {
                break;
            }
        }
        self.decode_due();
    }

    /// Decode the held access units whose pictures are due within
    /// [`DECODE_AHEAD`](crate::live_av::DECODE_AHEAD), in decode order; all of
    /// them without a running output clock. Returns when the next is due.
    fn decode_due(&mut self) -> Option<Instant> {
        loop {
            let path = self.video.as_mut()?;
            let pts_us = i64::try_from(path.held.front()?.unit.pts_us).unwrap_or(i64::MAX);
            let heard = heard_at(self.drive, self.audio.as_mut(), pts_us);
            let origin = self
                .drive
                .output_origin
                .and_then(|slot| slot.load().clone());
            let due = path.placing.decode_due(
                pts_us,
                heard,
                lead_of(self.drive),
                self.drive.cadence,
                origin.as_deref(),
                crate::live_av::DECODE_AHEAD,
            );
            if let Some(due) = due.filter(|due| *due > Instant::now()) {
                return Some(due);
            }
            self.decode_next();
        }
    }

    /// Decode the oldest held access unit. `false` when none is held.
    fn decode_next(&mut self) -> bool {
        let Some(path) = self.video.as_mut() else {
            return false;
        };
        let Some(Held { unit, fresh }) = path.held.pop_front() else {
            return false;
        };
        path.held_bytes -= unit.data.len();
        if unit.discontinuity {
            path.normalizer.mark_discontinuity();
        }
        if fresh {
            path.normalizer.mark_discontinuity();
            path.decoder = None;
        }
        let decoder = match path.decoder.as_mut() {
            Some(d) => d,
            None => match multiview_ffmpeg::H264PacketDecoder::new(Rational::new(1, MICROS)) {
                Ok(d) => path.decoder.insert(d),
                Err(err) => {
                    tracing::warn!(source = %self.drive.id, error = %err, "h264 decoder open failed");
                    return true;
                }
            },
        };
        let raw_pts = i64::try_from(unit.pts_us).ok();
        let pushed = match (&path.parameter_sets, unit.keyframe) {
            (Some(sets), true) => decoder
                .push(sets, raw_pts)
                .and_then(|()| decoder.push(&unit.data, raw_pts)),
            _ => decoder.push(&unit.data, raw_pts),
        };
        if let Err(err) = pushed {
            tracing::debug!(source = %self.drive.id, error = %err, "h264 push dropped an access unit; resync at next keyframe");
            self.publisher
                .status
                .mark_degraded(Degradation::DecodeError);
            path.resync();
            return true;
        }
        if let Some(refusal) = path.drain(self.drive, self.publisher, self.audio.as_mut()) {
            self.refuse(refusal);
        }
        true
    }

    fn audio(&mut self, unit: &IngestUnit) {
        use multiview_audio::format::{AudioBlock, AudioFormat, ChannelLayout};
        let (Some(path), Some(store)) = (self.audio.as_mut(), self.drive.audio) else {
            return;
        };
        // The 48 kHz tick count of the unit's µs timestamp, on a 32-bit
        // wrap (the rebaser unwraps it by design): keep the low 32 bits.
        let ticks = u128::from(unit.pts_us) * 48_000 / 1_000_000;
        let wire = u32::try_from(ticks & u128::from(u32::MAX)).unwrap_or(0);
        let pcm = match &mut path.decoder {
            AudioDecoder::Opus(decoder) => {
                self.publisher.status.add_bytes(unit.data.len());
                if decoder.push(&unit.data, Some(i64::from(wire))).is_err() {
                    return;
                }
                let mut pcm = Vec::new();
                while let Ok(Some(block)) = decoder.receive_block() {
                    pcm.extend(block.interleaved);
                }
                pcm
            }
            AudioDecoder::Aac { decoder, channels } => {
                self.publisher.status.add_bytes(unit.data.len());
                let mut packet = ffmpeg_next::Packet::copy(&unit.data);
                packet.set_pts(Some(i64::from(wire)));
                let Ok(pcm) = decoder.decode_interleaved(
                    &multiview_ffmpeg::EncodedPacket::from_audio_packet(packet),
                ) else {
                    return;
                };
                if *channels == 1 {
                    pcm.iter().flat_map(|s| [*s, *s]).collect()
                } else {
                    pcm
                }
            }
        };
        if pcm.is_empty() {
            return;
        }
        let Ok(block) =
            AudioBlock::from_interleaved(AudioFormat::new(48_000, ChannelLayout::Stereo), pcm)
        else {
            return;
        };
        // Placed ahead of the program bus's cursor (re-anchored per session,
        // after a gap and on an underrun) and stretched toward its target
        // lead, so the phone's crystal never drifts the sound away.
        let pts_us = i64::try_from(unit.pts_us).unwrap_or(i64::MAX);
        let (reanchors, late) = (
            path.placer.clock().reanchors(),
            path.placer.clock().late_frames(),
        );
        let placed = path
            .placer
            .place(store, pts_us, &block, unit.discontinuity)
            .is_ok();
        self.publisher.status.add_audio_cushion(
            path.placer.clock().reanchors().saturating_sub(reanchors),
            path.placer.clock().late_frames().saturating_sub(late),
        );
        if let Some(buffered) = path.placer.clock().buffered() {
            // The store runs at the canonical 48 kHz, as the gauge.
            self.publisher
                .status
                .set_audio_buffered(u64::try_from(buffered).unwrap_or(0));
        }
        if placed {
            self.publisher.status.mark_audio_decoded();
        }
    }
}

impl VideoPath {
    fn new(drive: &MoqDrive<'_>, track: &VideoTrack) -> Self {
        let parameter_sets = (!track.inline)
            .then(|| track.description.as_deref().and_then(avcc_parameter_sets))
            .flatten();
        Self {
            decoder: None,
            parameter_sets,
            fit: UprightFit::new(drive.tile_w, drive.tile_h, track.quarter_turns),
            scaler: None,
            normalizer: multiview_input::normalize::PtsNormalizer::new(
                multiview_input::normalize::WrapBits::None,
                Rational::new(1, MICROS),
                drive.cadence,
            ),
            gated: true,
            rate_start: Instant::now(),
            rate_frames: 0,
            rate_shown: 0,
            hostile_windows: 0,
            keyframes_only: false,
            arrivals: 0,
            arrivals_start: Instant::now(),
            held: std::collections::VecDeque::new(),
            held_bytes: 0,
            mark_next: false,
            delayed: crate::live_av::PictureDelay::new(),
            placing: crate::live_av::PictureClock::default(),
        }
    }

    /// Count one arriving access unit; per [`RATE_WINDOW`], enter or leave
    /// keyframes-only shedding at the flood line.
    fn count_arrival(&mut self, drive: &MoqDrive<'_>, max_fps: u32) {
        self.arrivals = self.arrivals.saturating_add(1);
        if self.arrivals_start.elapsed() < RATE_WINDOW {
            return;
        }
        let window = 2 * max_fps;
        let flooding = self.arrivals > window * RATE_HOSTILE_FACTOR;
        self.hostile_windows = if flooding {
            self.hostile_windows + 1
        } else {
            0
        };
        self.arrivals = 0;
        self.arrivals_start = Instant::now();
        if self.hostile_windows >= RATE_HOSTILE_WINDOWS && !self.keyframes_only {
            tracing::warn!(source = %drive.id, "moq video rate flood; shedding to keyframes only");
            self.keyframes_only = true;
        } else if self.hostile_windows == 0 && self.keyframes_only {
            tracing::info!(source = %drive.id, "moq video rate back under the flood line");
            self.keyframes_only = false;
            self.resync();
        }
    }

    /// Where a picture with sender time `raw_pts` (µs) goes on the output
    /// timeline: on its sound's tick (the placer's own mapping), or on the
    /// picture's own anchor while there is no sound. `None` without a
    /// running output clock or a timestamp.
    fn place(
        &mut self,
        drive: &MoqDrive<'_>,
        raw_pts: Option<i64>,
        sound: Option<&mut AudioPath>,
    ) -> Option<crate::live_av::Placement> {
        let pts_us = raw_pts?;
        let origin = drive.output_origin.and_then(|slot| slot.load().clone());
        let heard = heard_at(drive, sound, pts_us);
        self.placing.place(
            pts_us,
            heard,
            lead_of(drive),
            drive.cadence,
            origin.as_deref(),
        )
    }

    /// Drop decoder state and wait for the next keyframe (with in-band
    /// SPS/PPS), so a new coded size or a corrupt stretch starts clean.
    fn resync(&mut self) {
        self.decoder = None;
        self.normalizer.mark_discontinuity();
        // Held deltas cannot decode without their references: drop them up
        // to the next held keyframe (or gate arrivals if none is held).
        while self.held.front().is_some_and(|h| !h.unit.keyframe) {
            if let Some(h) = self.held.pop_front() {
                self.held_bytes -= h.unit.data.len();
            }
        }
        self.gated |= self.held.is_empty();
    }

    /// Decode what is ready and publish it. Runtime limits only ever degrade
    /// (drop, thin, resync, shed to keyframes); nothing here refuses.
    fn drain(
        &mut self,
        drive: &MoqDrive<'_>,
        publisher: &IngestPublisher,
        mut sound: Option<&mut AudioPath>,
    ) -> Option<Refusal> {
        let tag = CanvasColor::default().output_tag();
        loop {
            let decoder = self.decoder.as_mut()?;
            let picture = match decoder.receive_frame() {
                Ok(Some(picture)) => picture,
                Ok(None) => return None,
                Err(err) => {
                    tracing::debug!(source = %drive.id, error = %err, "moq video decode error; resync at next keyframe");
                    publisher.status.mark_degraded(Degradation::DecodeError);
                    self.resync();
                    return None;
                }
            };
            let (w, h) = (picture.frame.width(), picture.frame.height());
            if !publisher.limits.allows_size(w, h) {
                // Not shown; the next keyframe may be within the cap again
                // (an encoder restart at a new size).
                publisher
                    .status
                    .mark_degraded(Degradation::ResolutionTooHigh);
                self.resync();
                return None;
            }
            let window = 2 * publisher.limits.max_fps;
            if self.rate_start.elapsed() >= RATE_WINDOW {
                self.rate_start = Instant::now();
                self.rate_frames = 0;
                self.rate_shown = 0;
            }
            self.rate_frames += 1;
            if self.rate_frames > window * RATE_SOFT_NUM / 4 {
                publisher
                    .status
                    .mark_degraded(Degradation::FrameRateTooHigh);
            }
            if self.rate_shown >= window {
                // Thinned to the cap: decoded (references stay valid), not shown.
                continue;
            }
            self.rate_shown += 1;
            let Some(size) = self.fit.scaled_size(w, h) else {
                continue;
            };
            let tile_scaler = match &mut self.scaler {
                Some((at, current)) if *at == size => current,
                slot => &mut slot.insert((size, TileScaler::new(size.0, size.1))).1,
            };
            let Ok(scaled) = tile_scaler.convert(&picture.frame, own_colour(&picture), tag) else {
                continue;
            };
            let image = if self.fit.is_identity(w, h) {
                scaled
            } else {
                let Some(placed) = self.fit.place(&scaled, scaled.color()) else {
                    continue;
                };
                placed
            };
            let pts = self
                .normalizer
                .normalize(picture.raw_pts, 0)
                .unwrap_or(picture.meta.pts);
            let image = Arc::new(image);
            let dropped = self.delayed.dropped();
            match self.place(drive, picture.raw_pts, sound.as_deref_mut()) {
                Some((due, stamp)) => {
                    self.delayed
                        .push_at(drive.store, drive.lifecycle, image, pts, due, stamp);
                }
                None => {
                    self.delayed.push(drive.store, drive.lifecycle, image, pts);
                }
            }
            if self.delayed.dropped() != dropped {
                // The decoded line is full (decode ran ahead of the output
                // clock, e.g. before the programme starts): counted, shown.
                publisher.status.mark_degraded(Degradation::Overflow);
            }
            // Every decoded picture follows a keyframe (the loop gates on one).
            publisher.status.mark_video_decoded(true);
        }
    }
}

impl AudioPath {
    fn new(track: &multiview_moq::ingest::AudioTrack, lead: Duration) -> Result<Self, String> {
        let decoder = match &track.codec {
            AudioCodec::Opus => AudioDecoder::Opus(
                multiview_ffmpeg::OpusDecoder::new(Rational::new(1, 48_000))
                    .map_err(|e| e.to_string())?,
            ),
            AudioCodec::Aac { asc } => AudioDecoder::Aac {
                decoder: multiview_ffmpeg::StreamAudioDecoder::from_aac_config(
                    asc,
                    track.sample_rate,
                    track.channels,
                    Rational::new(1, 48_000),
                )
                .map_err(|e| e.to_string())?,
                channels: track.channels,
            },
        };
        Ok(Self {
            decoder,
            placer: multiview_audio::live_place::LiveAudioPlacer::with_lead(
                multiview_audio::format::AudioFormat::new(
                    48_000,
                    multiview_audio::format::ChannelLayout::Stereo,
                ),
                lead_frames(lead),
            ),
        })
    }
}

/// The SPS/PPS of an `avcC` record as Annex-B, or `None` if malformed.
#[must_use]
pub fn avcc_parameter_sets(avcc: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 5usize;
    let sps_count = usize::from(*avcc.get(at)? & 0x1f);
    at += 1;
    let mut read_sets = |count: usize, at: &mut usize| -> Option<()> {
        for _ in 0..count {
            let len = usize::from(u16::from_be_bytes([*avcc.get(*at)?, *avcc.get(*at + 1)?]));
            *at += 2;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(avcc.get(*at..*at + len)?);
            *at += len;
        }
        Some(())
    };
    read_sets(sps_count, &mut at)?;
    let pps_count = usize::from(*avcc.get(at)?);
    at += 1;
    read_sets(pps_count, &mut at)?;
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_possible_wrap,
        clippy::as_conversions,
        clippy::too_many_lines
    )]

    use super::*;

    use multiview_moq::ingest::{
        AudioTrack, Grants, IngestHub, LeaseRequest, SourcePolicy, Tracks,
    };
    use std::collections::HashMap;
    use std::time::SystemTime;

    /// Annex-B H.264 split into access units at each AUD (x264 `aud=1`).
    fn access_units(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 4 < stream.len() {
            if stream[i..i + 4] == [0, 0, 0, 1] && stream[i + 4] & 0x1f == 9 {
                starts.push(i);
                i += 4;
            } else {
                i += 1;
            }
        }
        starts.push(stream.len());
        starts
            .windows(2)
            .map(|w| stream[w[0]..w[1]].to_vec())
            .collect()
    }

    /// Raw AAC frames from an ADTS stream (headers stripped).
    fn adts_frames(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 7 <= stream.len() {
            assert_eq!(stream[i], 0xff, "ADTS sync");
            let header = if stream[i + 1] & 1 == 0 { 9 } else { 7 };
            let len = (usize::from(stream[i + 3] & 3) << 11)
                | (usize::from(stream[i + 4]) << 3)
                | usize::from(stream[i + 5] >> 5);
            out.push(stream[i + header..i + len].to_vec());
            i += len;
        }
        out
    }

    fn ffmpeg(args: &[&str]) -> bool {
        std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(args)
            .status()
            .is_ok_and(|s| s.success())
    }

    /// A tall (portrait, 360x640) clip whose top half is white and bottom
    /// half black, plus a 1 kHz mono AAC tone, through a real hub claim into
    /// the decode loop: the tile shows the picture upright and pillarboxed
    /// (white top, black bottom, black pillars), and the tone reaches the
    /// audio store with energy. Exercises the empty end-of-group frame skip
    /// upstream (units here are already payloads) and the status liveness.
    #[test]
    fn a_portrait_publisher_shows_upright_and_contained_with_its_tone() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("v.h264");
        let audio = dir.path().join("a.aac");
        if !ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=white:s=360x320:r=30,pad=360:640:0:0:black",
            "-frames:v",
            "60",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-x264-params",
            "aud=1:keyint=30:min-keyint=30:scenecut=0:bframes=0:repeat-headers=1",
            "-f",
            "h264",
            video.to_str().unwrap(),
        ]) || !ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:sample_rate=48000:duration=2",
            "-ac",
            "1",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            "-f",
            "adts",
            audio.to_str().unwrap(),
        ]) {
            eprintln!("ffmpeg CLI with libx264/aac unavailable; skipping");
            return;
        }
        let aus = access_units(&std::fs::read(&video).unwrap());
        let aacs = adts_frames(&std::fs::read(&audio).unwrap());
        assert_eq!(aus.len(), 60);

        let hub = IngestHub::new(HashMap::from([(
            "phone".to_owned(),
            SourcePolicy { audio: true },
        )]));
        let lease = hub
            .issue(
                "phone",
                LeaseRequest {
                    identity: "test".into(),
                    grants: Grants {
                        camera: true,
                        mic: true,
                    },
                    expires_at: SystemTime::now() + Duration::from_secs(60),
                    grant_id: None,
                },
            )
            .unwrap();
        let claim = hub
            .claim("phone", Some(&format!("ticket={}", lease.ticket)))
            .unwrap();
        claim.publish_tracks(
            &hub,
            Tracks {
                video: Some(VideoTrack {
                    name: "video".into(),
                    inline: true,
                    description: None,
                    coded: Some((360, 640)),
                    quarter_turns: 0,
                    flip: false,
                }),
                audio: Some(AudioTrack {
                    name: "audio".into(),
                    // AAC-LC, 48 kHz (index 3), mono.
                    codec: AudioCodec::Aac {
                        asc: bytes::Bytes::from_static(&[0x11, 0x88]),
                    },
                    sample_rate: 48_000,
                    channels: 1,
                }),
            },
        );
        for (n, au) in aus.iter().enumerate() {
            let pts = n as u64 * 33_333;
            assert!(claim.ring().try_push(IngestUnit {
                kind: UnitKind::Video,
                keyframe: multiview_moq::ingest::au_is_idr(au, true),
                data: bytes::Bytes::from(au.clone()),
                pts_us: pts,
                discontinuity: n == 0,
            }));
        }
        for (n, frame) in aacs.iter().enumerate() {
            claim.ring().try_push(IngestUnit {
                kind: UnitKind::Audio,
                data: bytes::Bytes::from(frame.clone()),
                pts_us: n as u64 * 1_000_000 * 1024 / 48_000,
                keyframe: false,
                discontinuity: n == 0,
            });
        }
        assert_eq!(claim.ring().dropped(), 0, "within ring bounds");
        claim.ring().close();

        let store = crate::source_rails::empty_store("phone");
        let sound = crate::audio::new_store();
        let stop = AtomicBool::new(false);
        let drive = MoqDrive {
            id: "phone",
            hub: Some(&hub),
            audio: Some(&sound),
            store: &store,
            tile_w: 640,
            tile_h: 360,
            cadence: Rational::new(30, 1),
            lifecycle: 1,
            output_origin: None,
        };
        let publisher = hub.take_publisher("phone").expect("catalog accepted");
        Session::new(&drive, &publisher, 1).run(&stop);

        let tile = store.slot().load().expect("a picture was published");
        assert_eq!((tile.width(), tile.height()), (640, 360));
        let y = |x: u32, row: u32| tile.y_plane()[(row * 640 + x) as usize];
        // Contained: 202 wide pillar centred at 320 (aspect 9:16 at height 360).
        assert!(y(20, 180) < 30, "left pillar black: {}", y(20, 180));
        assert!(y(620, 180) < 30, "right pillar black: {}", y(620, 180));
        assert!(y(320, 40) > 200, "upright: top half white: {}", y(320, 40));
        assert!(
            y(320, 320) < 40,
            "upright: bottom half black: {}",
            y(320, 320)
        );
        assert!(
            y(232, 40) > 200 && y(408, 40) > 200,
            "not cropped: full width shown"
        );

        let (_, pcm) = sound.latest_pcm(48_000, 48_000).expect("audio published");
        let rms =
            (pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / pcm.len() as f64).sqrt();
        assert!(rms > 0.05, "tone energy reached the store: rms {rms}");

        let status = hub.status("phone", &lease.lease_id).unwrap();
        assert!(status.video && status.audio, "receiving both: {status:?}");
        assert!(status.decoded_keyframe);
    }

    fn encode(path: &std::path::Path, size: &str, frames: u32) -> Option<Vec<Vec<u8>>> {
        ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=s={size}:r=30"),
            "-frames:v",
            &frames.to_string(),
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-x264-params",
            "aud=1:keyint=30:bframes=0:repeat-headers=1",
            "-f",
            "h264",
            path.to_str().unwrap(),
        ])
        .then(|| access_units(&std::fs::read(path).unwrap()))
    }

    fn claim_on(hub: &IngestHub, id: &str, mic: bool) -> multiview_moq::ingest::IngestClaim {
        let lease = hub
            .issue(
                id,
                LeaseRequest {
                    identity: "t".into(),
                    grants: Grants { camera: true, mic },
                    expires_at: SystemTime::now() + Duration::from_secs(60),
                    grant_id: None,
                },
            )
            .unwrap();
        hub.claim(id, Some(&format!("ticket={}", lease.ticket)))
            .unwrap()
    }

    fn video_track() -> VideoTrack {
        VideoTrack {
            name: "v".into(),
            inline: true,
            description: None,
            coded: None,
            quarter_turns: 0,
            flip: false,
        }
    }

    fn push_video(claim: &multiview_moq::ingest::IngestClaim, aus: &[Vec<u8>], start: usize) {
        for (n, au) in aus.iter().enumerate() {
            assert!(claim.ring().try_push(IngestUnit {
                kind: UnitKind::Video,
                keyframe: multiview_moq::ingest::au_is_idr(au, true),
                data: bytes::Bytes::from(au.clone()),
                pts_us: (start + n) as u64 * 33_333,
                discontinuity: false,
            }));
        }
    }

    /// Security review 4c: a runtime frame-rate flood (8x the cap, for
    /// longer than the old hostile line of 3 windows) never closes the
    /// session: the decoder sheds to keyframes only (bounded cost), the
    /// status reports `frame_rate_too_high`, and pictures keep showing.
    #[test]
    fn a_frame_rate_flood_degrades_to_keyframes_and_never_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let Some(aus) = encode(&dir.path().join("flood.h264"), "320x240", 90) else {
            eprintln!("ffmpeg CLI with libx264 unavailable; skipping");
            return;
        };
        let limits = multiview_moq::ingest::IngestLimits {
            max_fps: 2,
            ..multiview_moq::ingest::DEFAULT_LIMITS
        };
        let hub = IngestHub::with_limits(
            HashMap::from([("cam".to_owned(), SourcePolicy { audio: false })]),
            limits,
        );
        let claim = claim_on(&hub, "cam", false);
        claim.publish_tracks(
            &hub,
            Tracks {
                video: Some(video_track()),
                audio: None,
            },
        );
        let store = crate::source_rails::empty_store("cam");
        let stop = AtomicBool::new(false);
        let publisher = hub.take_publisher("cam").unwrap();
        std::thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                // 32 fps for ~8.4 s against a cap of 2: 16x, past 3 windows.
                for round in 0..3 {
                    for (n, au) in aus.iter().enumerate() {
                        let _ = claim.ring().try_push(IngestUnit {
                            kind: UnitKind::Video,
                            keyframe: multiview_moq::ingest::au_is_idr(au, true),
                            data: bytes::Bytes::from(au.clone()),
                            pts_us: (round * aus.len() + n) as u64 * 31_250,
                            discontinuity: false,
                        });
                        std::thread::sleep(Duration::from_micros(31_250));
                    }
                }
                claim.ring().close();
            });
            let drive = MoqDrive {
                id: "cam",
                hub: Some(&hub),
                audio: None,
                store: &store,
                tile_w: 640,
                tile_h: 360,
                cadence: Rational::new(30, 1),
                lifecycle: 1,
                output_origin: None,
            };
            Session::new(&drive, &publisher, 1).run(&stop);
            feeder.join().unwrap();
        });
        assert_eq!(publisher.fence.reason(), None, "a flood is never refused");
        assert!(store.slot().load().is_some(), "pictures keep showing");
        assert_eq!(
            publisher.status.degraded_now(),
            Some(Degradation::FrameRateTooHigh),
            "the app is told to lower its rate"
        );
    }

    /// Owner rule (3): a decoded picture over the size cap (1280x720 against
    /// a test cap of 640x480, under-declared in the catalog) is dropped and
    /// reported, never shown, and the session is **kept**. When the encoder
    /// restarts at an allowed size, the next keyframe shows again in the
    /// same session (owner rule 4: changed coded size after a restart).
    #[test]
    fn an_over_cap_picture_degrades_and_a_restarted_encoder_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let (Some(big), Some(small)) = (
            encode(&dir.path().join("big.h264"), "1280x720", 3),
            encode(&dir.path().join("small.h264"), "320x240", 3),
        ) else {
            eprintln!("ffmpeg CLI with libx264 unavailable; skipping");
            return;
        };
        let limits = multiview_moq::ingest::IngestLimits {
            max_width: 640,
            max_height: 480,
            ..multiview_moq::ingest::DEFAULT_LIMITS
        };
        let hub = IngestHub::with_limits(
            HashMap::from([("cam".to_owned(), SourcePolicy { audio: false })]),
            limits,
        );
        let claim = claim_on(&hub, "cam", false);
        claim.publish_tracks(
            &hub,
            Tracks {
                video: Some(video_track()),
                audio: None,
            },
        );
        push_video(&claim, &big, 0);
        push_video(&claim, &small, 3);
        claim.ring().close();
        let store = crate::source_rails::empty_store("cam");
        let drive = MoqDrive {
            id: "cam",
            hub: Some(&hub),
            audio: None,
            store: &store,
            tile_w: 640,
            tile_h: 360,
            cadence: Rational::new(30, 1),
            lifecycle: 1,
            output_origin: None,
        };
        let publisher = hub.take_publisher("cam").unwrap();
        Session::new(&drive, &publisher, 1).run(&AtomicBool::new(false));
        assert_eq!(
            publisher.fence.reason(),
            None,
            "the session was not refused"
        );
        let tile = store
            .slot()
            .load()
            .expect("the in-cap encoder restart is shown");
        assert_eq!((tile.width(), tile.height()), (640, 360));
    }

    /// Owner rule (4): an audio-only stretch (video dropped by a catalog
    /// update) keeps decoding audio, and video returning later in the same
    /// session (at a new coded size) is shown again from its keyframe.
    #[test]
    fn audio_continues_while_video_is_away_and_video_returns() {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("a.aac");
        let (Some(first), Some(later), true) = (
            encode(&dir.path().join("a.h264"), "640x360", 3),
            encode(&dir.path().join("b.h264"), "360x640", 3),
            ffmpeg(&[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:sample_rate=48000:duration=1",
                "-ac",
                "1",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-f",
                "adts",
                audio.to_str().unwrap(),
            ]),
        ) else {
            eprintln!("ffmpeg CLI with libx264/aac unavailable; skipping");
            return;
        };
        let aacs = adts_frames(&std::fs::read(&audio).unwrap());
        let hub = IngestHub::new(HashMap::from([(
            "phone".to_owned(),
            SourcePolicy { audio: true },
        )]));
        let claim = claim_on(&hub, "phone", true);
        let audio_track = AudioTrack {
            name: "a".into(),
            codec: AudioCodec::Aac {
                asc: bytes::Bytes::from_static(&[0x11, 0x88]),
            },
            sample_rate: 48_000,
            channels: 1,
        };
        claim.publish_tracks(
            &hub,
            Tracks {
                video: Some(video_track()),
                audio: Some(audio_track.clone()),
            },
        );
        let publisher = hub.take_publisher("phone").unwrap();
        let store = crate::source_rails::empty_store("phone");
        let sound = crate::audio::new_store();
        let drive = MoqDrive {
            id: "phone",
            hub: Some(&hub),
            audio: Some(&sound),
            store: &store,
            tile_w: 640,
            tile_h: 360,
            cadence: Rational::new(30, 1),
            lifecycle: 1,
            output_origin: None,
        };
        let mut session = Session::new(&drive, &publisher, 1);
        let pump = |session: &mut Session<'_>| {
            while let Some(unit) = publisher.ring.pop() {
                session.follow_tracks();
                match unit.kind {
                    UnitKind::Video => session.video(&unit),
                    UnitKind::Audio => session.audio(&unit),
                }
            }
        };
        push_video(&claim, &first, 0);
        pump(&mut session);
        assert!(store.slot().load().is_some(), "landscape shown");

        // Video leaves; audio alone for ~0.5 s.
        claim.publish_tracks(
            &hub,
            Tracks {
                video: None,
                audio: Some(audio_track.clone()),
            },
        );
        for (n, frame) in aacs.iter().take(24).enumerate() {
            claim.ring().try_push(IngestUnit {
                kind: UnitKind::Audio,
                data: bytes::Bytes::from(frame.clone()),
                pts_us: 200_000 + n as u64 * 1_000_000 * 1024 / 48_000,
                keyframe: false,
                discontinuity: n == 0,
            });
        }
        pump(&mut session);
        assert!(
            session.video.is_none(),
            "the video path closed with its track"
        );
        let (_, pcm) = sound
            .latest_pcm(48_000, 24_000)
            .expect("audio while video is away");
        assert!(pcm.iter().any(|s| s.abs() > 0.05), "tone energy");

        // Video returns, portrait (an encoder restart at a new coded size).
        claim.publish_tracks(
            &hub,
            Tracks {
                video: Some(video_track()),
                audio: Some(audio_track),
            },
        );
        push_video(&claim, &later, 40);
        pump(&mut session);
        let tile = store.slot().load().unwrap();
        // Portrait in a landscape tile: pillarboxed (black at the left edge).
        assert!(
            tile.y_plane()[180 * 640 + 10] < 30,
            "returned video is contained"
        );
        assert_eq!(publisher.fence.reason(), None);
    }

    /// The operator's lead reaches a running session: the audio placer and
    /// the picture delay follow `IngestHub::set_lead` without a reconnect,
    /// the status reports it, and a source without a set lead plays at the
    /// hub default.
    #[test]
    fn a_running_session_follows_the_operators_lead() {
        let hub = IngestHub::new(HashMap::from([(
            "phone".to_owned(),
            SourcePolicy { audio: true },
        )]));
        let claim = claim_on(&hub, "phone", true);
        claim.publish_tracks(
            &hub,
            Tracks {
                video: Some(video_track()),
                audio: Some(AudioTrack {
                    name: "a".into(),
                    codec: AudioCodec::Opus,
                    sample_rate: 48_000,
                    channels: 2,
                }),
            },
        );
        let publisher = hub.take_publisher("phone").unwrap();
        let store = crate::source_rails::empty_store("phone");
        let sound = crate::audio::new_store();
        let drive = MoqDrive {
            id: "phone",
            hub: Some(&hub),
            audio: Some(&sound),
            store: &store,
            tile_w: 640,
            tile_h: 360,
            cadence: Rational::new(30, 1),
            lifecycle: 1,
            output_origin: None,
        };
        let mut session = Session::new(&drive, &publisher, 1);
        let placer_lead =
            |session: &Session<'_>| session.audio.as_ref().map(|a| a.placer.clock().lead());
        assert_eq!(session.follow_lead(), multiview_moq::ingest::DEFAULT_LEAD);
        assert_eq!(placer_lead(&session), Some(4_800));
        hub.set_lead("phone", Duration::from_millis(250));
        assert_eq!(session.follow_lead(), Duration::from_millis(250));
        assert_eq!(placer_lead(&session), Some(12_000), "the sound moved");
        // Out of range is clamped, never applied raw.
        hub.set_lead("phone", Duration::from_secs(5));
        assert_eq!(session.follow_lead(), Duration::from_secs(1));
        assert_eq!(placer_lead(&session), Some(48_000));
        assert_eq!(publisher.fence.reason(), None, "no reconnect");
    }

    /// Decode cost of the policy ceiling: software H.264 at 1080p30 and
    /// 1080p60 (release builds give the real number; run with
    /// `--ignored --nocapture`).
    #[test]
    #[ignore = "measurement, not a check: run explicitly in release"]
    fn measure_1080p_decode_cost() {
        let dir = tempfile::tempdir().unwrap();
        for fps in [30u32, 60] {
            let video = dir.path().join(format!("v{fps}.h264"));
            assert!(ffmpeg(&[
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=s=1920x1080:r={fps}"),
                "-t",
                "4",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-b:v",
                "8M",
                "-x264-params",
                &format!("aud=1:keyint={fps}:bframes=0:repeat-headers=1"),
                "-f",
                "h264",
                video.to_str().unwrap(),
            ]));
            let aus = access_units(&std::fs::read(&video).unwrap());
            let mut decoder =
                multiview_ffmpeg::H264PacketDecoder::new(Rational::new(1, MICROS)).unwrap();
            let started = Instant::now();
            let mut frames = 0u32;
            for (n, au) in aus.iter().enumerate() {
                decoder
                    .push(au, Some(n as i64 * 1_000_000 / i64::from(fps)))
                    .unwrap();
                while let Ok(Some(_)) = decoder.receive_frame() {
                    frames += 1;
                }
            }
            let elapsed = started.elapsed();
            let per_frame = elapsed / frames.max(1);
            let load = per_frame.as_secs_f64() * f64::from(fps);
            println!(
                "1080p{fps}: {frames} frames in {elapsed:?}: {per_frame:?}/frame = {:.0}% of one core",
                load * 100.0
            );
        }
    }

    #[test]
    fn avcc_record_to_annexb_parameter_sets() {
        // version 1, profile/compat/level, 0xff (4-byte lengths), 1 SPS, 1 PPS.
        let avcc = [
            1, 0x42, 0xc0, 0x1e, 0xff, 0xe1, 0, 3, 0x67, 0xaa, 0xbb, 1, 0, 2, 0x68, 0xcc,
        ];
        assert_eq!(
            avcc_parameter_sets(&avcc).unwrap(),
            vec![0, 0, 0, 1, 0x67, 0xaa, 0xbb, 0, 0, 0, 1, 0x68, 0xcc]
        );
        assert_eq!(avcc_parameter_sets(&avcc[..9]), None, "truncated");
        assert_eq!(avcc_parameter_sets(&[]), None);
    }
}
