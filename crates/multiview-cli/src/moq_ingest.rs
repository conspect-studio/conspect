//! The `MoQ` ingest drive loop (docs/architecture/moq-ingest.md).
//!
//! One loop per `moq` source, on its ingest thread. It waits for the hub to
//! hand over a publisher whose catalog was accepted, then pops units from the
//! publisher's bounded ring and decodes them:
//!
//! * video: H.264 → NV12, shown **upright and contained** in the tile
//!   ([`UprightFit`]: catalog rotation applied, aspect kept, black bars, never
//!   stretched or cropped). A coded-size change mid-session refits from the
//!   next picture. A decoded size or a measured rate over the policy ends the
//!   session with a refusal.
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
    AudioCodec, EndReason, IngestHub, IngestPublisher, IngestUnit, Refusal, UnitKind, VideoTrack,
};

use crate::pipeline::{own_colour, sleep_interruptible, TileScaler};
use crate::upright_fit::UprightFit;

/// Microsecond media clock of the hang legacy container.
const MICROS: i64 = 1_000_000;

/// What a `moq` source's drive loop needs from its ingest plan.
pub(crate) struct MoqDrive<'a> {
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
}

/// Wait for publishers and ingest each until it goes or `stop` is raised.
pub(crate) fn drive_moq(drive: &MoqDrive<'_>, stop: &AtomicBool) {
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
        tracing::info!(source = %drive.id, "moq publisher gone; tile holds last-good → NO_SIGNAL");
    }
}

/// Frames counted per rate window; a window over the cap by 25% refuses.
const RATE_WINDOW: Duration = Duration::from_secs(2);

struct Session<'a> {
    drive: &'a MoqDrive<'a>,
    publisher: &'a IngestPublisher,
    ssrc: u32,
    video: Option<VideoPath>,
    audio: Option<AudioPath>,
}

struct VideoPath {
    decoder: Option<multiview_ffmpeg::H264PacketDecoder>,
    /// avcC parameter sets as Annex-B, prepended to each `avc1` keyframe.
    parameter_sets: Option<Vec<u8>>,
    fit: UprightFit,
    scaler: Option<((u32, u32), TileScaler)>,
    normalizer: multiview_input::normalize::PtsNormalizer,
    /// Waiting for a keyframe (session start, or after a ring gap).
    gated: bool,
    rate_start: Instant,
    rate_frames: u32,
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
    rebaser: multiview_input::rtp_audio::RtpAudioRebaser,
}

impl<'a> Session<'a> {
    fn new(drive: &'a MoqDrive<'a>, publisher: &'a IngestPublisher, ssrc: u32) -> Self {
        let video = publisher.tracks.video.as_ref().map(|track| VideoPath::new(drive, track));
        let audio = match (&publisher.tracks.audio, drive.audio) {
            (Some(track), Some(_)) => AudioPath::new(track).map_err(|err| {
                tracing::warn!(source = %drive.id, error = %err, "moq audio decoder open failed");
            }).ok(),
            _ => None,
        };
        Self {
            drive,
            publisher,
            ssrc,
            video,
            audio,
        }
    }

    fn run(&mut self, stop: &AtomicBool) {
        let ring = &self.publisher.ring;
        while !stop.load(Ordering::Acquire) && !ring.is_ended() {
            let Some(unit) = ring.pop() else {
                sleep_interruptible(Duration::from_millis(5), stop);
                continue;
            };
            match unit.kind {
                UnitKind::Video => self.video(&unit),
                UnitKind::Audio => self.audio(&unit),
            }
            if self.publisher.fence.reason().is_some() {
                // Refused by the decoder, revoked, or replaced: stop decoding
                // now; the transport side closes the session.
                return;
            }
        }
    }

    fn refuse(&self, refusal: Refusal) {
        tracing::warn!(source = %self.drive.id, refusal = refusal.as_str(), "moq ingest refused");
        self.publisher.fence.fire(EndReason::Refused(refusal));
    }

    fn video(&mut self, unit: &IngestUnit) {
        let Some(path) = self.video.as_mut() else {
            return;
        };
        if unit.discontinuity {
            path.normalizer.mark_discontinuity();
            path.gated = true;
        }
        if path.gated && !unit.keyframe {
            return;
        }
        path.gated = false;
        let decoder = match path.decoder.as_mut() {
            Some(d) => d,
            None => match multiview_ffmpeg::H264PacketDecoder::new(Rational::new(1, MICROS)) {
                Ok(d) => path.decoder.insert(d),
                Err(err) => {
                    tracing::warn!(source = %self.drive.id, error = %err, "h264 decoder open failed");
                    return;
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
            tracing::debug!(source = %self.drive.id, error = %err, "h264 push dropped an access unit");
            return;
        }
        if let Some(refusal) = path.drain(self.drive, self.publisher) {
            self.refuse(refusal);
        }
    }

    fn audio(&mut self, unit: &IngestUnit) {
        let (Some(path), Some(store)) = (self.audio.as_mut(), self.drive.audio) else {
            return;
        };
        // The 48 kHz tick count of the unit's µs timestamp, on a 32-bit
        // wrap (the rebaser unwraps it).
        let ticks = (u128::from(unit.pts_us) * 48_000 / 1_000_000) as u64;
        #[allow(clippy::cast_possible_truncation)]
        // reason: the rebaser consumes a wrapping 32-bit clock by design.
        let wire = ticks as u32;
        let anchor = path.rebaser.rebase(wire, self.ssrc, unit.discontinuity);
        let pcm = match &mut path.decoder {
            AudioDecoder::Opus(decoder) => {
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
                let mut packet = ffmpeg_next::Packet::copy(&unit.data);
                packet.set_pts(Some(i64::from(wire)));
                let Ok(pcm) = decoder
                    .decode_interleaved(&multiview_ffmpeg::EncodedPacket::from_audio_packet(packet))
                else {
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
        use multiview_audio::format::{AudioBlock, AudioFormat, ChannelLayout};
        let Ok(block) = AudioBlock::from_interleaved(AudioFormat::new(48_000, ChannelLayout::Stereo), pcm) else {
            return;
        };
        if store.publish_at(anchor.store_frame, &block).is_ok() {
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
        }
    }

    /// Decode what is ready and publish it; a policy breach returns its refusal.
    fn drain(&mut self, drive: &MoqDrive<'_>, publisher: &IngestPublisher) -> Option<Refusal> {
        let tag = CanvasColor::default().output_tag();
        let decoder = self.decoder.as_mut()?;
        loop {
            let picture = match decoder.receive_frame() {
                Ok(Some(picture)) => picture,
                Ok(None) => return None,
                Err(err) => {
                    tracing::debug!(source = %drive.id, error = %err, "moq video decode error");
                    return None;
                }
            };
            let (w, h) = (picture.frame.width(), picture.frame.height());
            if !publisher.limits.allows_size(w, h) {
                return Some(Refusal::ResolutionTooHigh);
            }
            self.rate_frames += 1;
            if self.rate_start.elapsed() >= RATE_WINDOW {
                let allowed = publisher.limits.max_fps * 5 / 4 * 2;
                let over = self.rate_frames > allowed;
                self.rate_start = Instant::now();
                self.rate_frames = 0;
                if over {
                    return Some(Refusal::FrameRateTooHigh);
                }
            }
            let Some(size) = self.fit.scaled_size(w, h) else {
                continue;
            };
            let scaler = match &mut self.scaler {
                Some((at, scaler)) if *at == size => scaler,
                slot => &mut slot.insert((size, TileScaler::new(size.0, size.1))).1,
            };
            let Ok(scaled) = scaler.convert(&picture.frame, own_colour(&picture), tag) else {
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
                .unwrap_or_else(|_| picture.meta.pts);
            drive.store.publish_arc_with_source_time(
                Arc::new(image),
                pts,
                Some(multiview_framestore::tile::SourceFrameTime {
                    event_clock: None,
                    pts,
                    generation: drive.lifecycle,
                }),
            );
            // Every decoded picture follows a keyframe (the loop gates on one).
            publisher.status.mark_video_decoded(true);
        }
    }
}

impl AudioPath {
    fn new(track: &multiview_moq::ingest::AudioTrack) -> Result<Self, String> {
        let decoder = match &track.codec {
            AudioCodec::Opus => AudioDecoder::Opus(
                multiview_ffmpeg::OpusDecoder::new(Rational::new(1, 48_000)).map_err(|e| e.to_string())?,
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
            rebaser: multiview_input::rtp_audio::RtpAudioRebaser::new(48_000, 48_000),
        })
    }
}

/// The SPS/PPS of an `avcC` record as Annex-B, or `None` if malformed.
#[must_use]
pub(crate) fn avcc_parameter_sets(avcc: &[u8]) -> Option<Vec<u8>> {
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
    #![allow(clippy::unwrap_used)]

    use super::*;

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
