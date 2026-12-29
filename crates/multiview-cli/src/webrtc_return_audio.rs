//! Mix-minus return audio on a `webrtc` / `whip_push` output (#1070
//! follow-up 2).
//!
//! A WebRTC output carries no AAC: the encode-once fan-out's audio stages are
//! AAC, which a browser cannot play over WebRTC. An output that declares
//! `exclude` instead carries its own return as Opus. The bake consumer hands
//! each such output the post-loudnorm return block it already computes (the
//! same block the muxed outputs encode and the WHEP preview hears) together
//! with the block's absolute output-timeline sample position; a per-output
//! pump thread Opus-encodes it and pushes [`EgressMedia::Audio`] samples onto
//! that output's own egress sink, next to the video the sink runner pushes.
//!
//! ## Timing (invariant #3)
//!
//! The RTP timestamp is the block's output-timeline frame (the bus sample
//! clock, a pure function of the tick counter) plus the Opus frame offset
//! within the contiguous run — the same 48 kHz clock the muxed outputs' AAC
//! is stamped on, and the video's 90 kHz RTP clock is the same tick counter.
//! A gap (a block dropped at the hand-off) restarts the encoder at the next
//! block's position, so a timestamp never slides off the timeline.
//!
//! ## Isolation (invariants #1 / #10)
//!
//! The consumer's hand-off is a bounded `try_send`: a full queue drops the
//! block (the pump then restarts at the next position), so a slow Opus
//! encoder can never back-pressure the consumer, let alone the engine. The
//! egress sink is the output's bounded drop-oldest feed.

use multiview_clocksys::SpawnAs as _;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;

use multiview_audio::format::AudioBlock;
use multiview_webrtc::egress::{EgressMedia, EgressSample, EgressSink};

/// Blocks queued between the consumer and one pump (one tick each).
const HANDOFF_DEPTH: usize = 16;

/// Program Opus bit rate for a return (the WHEP preview's rate).
const RETURN_OPUS_BIT_RATE: usize = 96_000;

/// One return block on the timeline: its first frame's absolute output-timeline
/// position (48 kHz) and the interleaved stereo PCM.
struct Positioned {
    start: i64,
    block: AudioBlock,
}

/// The consumer's end of one WebRTC output's return pump: which return it
/// hears and the bounded hand-off to its thread.
pub struct ReturnEgress {
    /// The return's index on the bus (the order of `take_returns`).
    return_index: usize,
    tx: SyncSender<Positioned>,
    /// Blocks dropped at the hand-off (pump behind).
    dropped: u64,
}

impl ReturnEgress {
    /// The return this output hears.
    #[must_use]
    pub const fn return_index(&self) -> usize {
        self.return_index
    }

    /// Offer one return block positioned at `start` (output-timeline frame).
    /// Never blocks: a full or closed hand-off drops the block.
    pub fn offer(&mut self, start: i64, block: AudioBlock) {
        match self.tx.try_send(Positioned { start, block }) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.dropped = self.dropped.saturating_add(1);
            }
        }
    }

    /// Blocks dropped at the hand-off so far.
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// Spawn the pump for one WebRTC output hearing return `return_index`. The
/// thread ends when the returned [`ReturnEgress`] is dropped (end of run).
///
/// # Errors
/// The thread could not be spawned.
pub fn spawn_return_egress(
    output_id: &str,
    return_index: usize,
    sink: EgressSink,
) -> std::io::Result<(ReturnEgress, JoinHandle<()>)> {
    let (tx, rx) = sync_channel(HANDOFF_DEPTH);
    let id = output_id.to_owned();
    // The output's `produces_audio` flag was declared at registration (the
    // pipeline's shared predicate); the pump only clears it on a failure and
    // restores it when its encoder opens again.
    let handle = std::thread::Builder::new()
        .name(format!("webrtc-return-{output_id}"))
        .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
            pump(&id, &rx, &sink);
        })?;
    Ok((
        ReturnEgress {
            return_index,
            tx,
            dropped: 0,
        },
        handle,
    ))
}

/// One contiguous Opus run: the encoder and the timeline frame its PTS 0 is.
struct Run {
    encoder: multiview_ffmpeg::OpusEncoder,
    base: i64,
    /// The timeline frame the next pushed block must start at.
    next: i64,
}

fn pump(id: &str, rx: &Receiver<Positioned>, sink: &EgressSink) {
    let mut run: Option<Run> = None;
    let mut failed = false;
    for Positioned { start, block } in rx {
        if run.as_ref().is_some_and(|r| r.next != start) {
            // A dropped block: restart on the timeline, never slide.
            run = None;
        }
        if run.is_none() {
            match multiview_ffmpeg::OpusEncoder::new(RETURN_OPUS_BIT_RATE) {
                Ok(encoder) => {
                    if failed {
                        // Recovered: new sessions advertise audio again; a
                        // push connected meanwhile stays video-only until
                        // its next reconnect.
                        tracing::info!(output = id, "return Opus encoder recovered");
                        failed = false;
                    }
                    sink.set_produces_audio(true);
                    run = Some(Run {
                        encoder,
                        base: start,
                        next: start,
                    });
                }
                Err(err) => {
                    if !failed {
                        tracing::warn!(output = id, error = %err, "return Opus encoder unavailable; output video-only");
                        failed = true;
                    }
                    // New sessions no longer advertise audio it cannot send.
                    sink.set_produces_audio(false);
                    continue;
                }
            }
        }
        let Some(current) = run.as_mut() else {
            continue;
        };
        let frames = i64::try_from(block.frame_count()).unwrap_or(i64::MAX);
        current.next = current.next.saturating_add(frames);
        if let Err(err) = current.encoder.push_interleaved_f32(block.interleaved()) {
            tracing::debug!(output = id, error = %err, "return Opus encode failed; restarting");
            run = None;
            continue;
        }
        drain(current, sink);
    }
    // The output's video runner closes the sink at end of programme.
    sink.set_produces_audio(false);
}

fn drain(run: &mut Run, sink: &EgressSink) {
    while let Ok(Some(packet)) = run.encoder.receive_packet() {
        let Some(bytes) = packet.payload() else {
            continue;
        };
        let pts = run.base.saturating_add(packet.pts().unwrap_or(0));
        let sample = EgressSample {
            media: EgressMedia::Audio,
            rtp_timestamp: EgressMedia::Audio
                .rtp_timestamp(pts, multiview_core::time::Rational::new(1, 48_000)),
            keyframe: false,
            data: bytes.to_vec(),
            cast: None,
        };
        // The eviction flag is the drop-oldest "consumer behind" signal.
        let _ = sink.push(sample);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;
    use multiview_audio::{AudioFormat, ChannelLayout};
    use multiview_webrtc::egress::egress_feed;

    fn block(frames: usize) -> AudioBlock {
        AudioBlock::silence(AudioFormat::new(48_000, ChannelLayout::Stereo), frames)
    }

    #[test]
    fn a_gap_restarts_on_the_timeline_and_never_slides() {
        let (sink, feed) = egress_feed();
        let (mut egress, handle) = spawn_return_egress("w", 0, sink).unwrap();
        // 5 ticks of 1920 frames from 0, then a gap of one tick, then 5 more.
        for i in 0..5 {
            egress.offer(i * 1920, block(1920));
        }
        for i in 6..11 {
            egress.offer(i * 1920, block(1920));
        }
        drop(egress);
        handle.join().unwrap();
        let mut stamps: Vec<i64> = Vec::new();
        while let Some(sample) = feed.pop() {
            assert_eq!(sample.media, EgressMedia::Audio);
            // Undo the 2^32 wrap of a (priming) stamp just below 0.
            let raw = i64::from(sample.rtp_timestamp);
            stamps.push(if raw >= 1 << 31 { raw - (1 << 32) } else { raw });
        }
        assert!(stamps.len() > 8, "{stamps:?}");
        // The first run starts at frame 0 (less the encoder priming, under
        // one 20 ms frame); the second at the gap's far side, never at the
        // first run's continuation (5 * 1920).
        let near = |at: i64| stamps.iter().any(|&s| (s - at).abs() < 960);
        assert!(near(0), "{stamps:?}");
        assert!(near(6 * 1920), "{stamps:?}");
        let second = stamps.iter().position(|&s| s >= 6 * 1920 - 960).unwrap();
        assert!(
            stamps[second] >= 6 * 1920 - 960,
            "the second run starts on the timeline: {stamps:?}"
        );
        for pair in stamps.windows(2) {
            assert!(pair[1] > pair[0], "monotonic: {stamps:?}");
        }
    }

    /// Stereo block of `frames` frames on the timeline from `start`: silence,
    /// then a 1 kHz tone (amplitude 0.5) from timeline frame `onset` on.
    fn tone_from(start: i64, frames: usize, onset: i64) -> AudioBlock {
        let mut samples = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let t = start + i64::try_from(n).unwrap();
            let v = if t >= onset {
                // 1 kHz at 48 kHz: a 48-sample period.
                let k = i32::try_from((t - onset) % 48).unwrap();
                let phase = 2.0 * std::f32::consts::PI * f32::from(u8::try_from(k).unwrap()) / 48.0;
                0.5 * phase.sin()
            } else {
                0.0
            };
            samples.extend([v, v]);
        }
        AudioBlock::from_interleaved(AudioFormat::new(48_000, ChannelLayout::Stereo), samples)
            .unwrap()
    }

    /// Review Q3 (lead): where a sound lands against the picture. A WebRTC
    /// receiver plays each Opus packet's decoded samples from that packet's
    /// RTP timestamp (RTP carries no pre-skip), so this places every decoded
    /// packet at its stamp and finds a tone onset placed at a known
    /// output-timeline frame: at the start of a run and after a gap restart
    /// (a new encoder, its lookahead again). The offset is measured, not
    /// assumed, and must not grow per restart.
    #[test]
    #[allow(
        clippy::as_conversions,
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation
    )]
    fn a_sound_lands_on_its_timeline_frame_at_start_and_after_a_restart() {
        const TICK: i64 = 1920;
        // Run 1: ticks 0..6, onset mid-tick 3. Gap: tick 6 dropped.
        // Run 2: ticks 7..14, onset mid-tick 10 (run 2 starts silent until
        // its own onset). 13 blocks: under the hand-off depth, so nothing is
        // dropped but the gap itself.
        let onsets = [3 * TICK + 700, 10 * TICK + 300];
        let (sink, feed) = egress_feed();
        let (mut egress, handle) = spawn_return_egress("w", 0, sink).unwrap();
        for i in (0..6).chain(7..14) {
            let onset = if i < 6 { onsets[0] } else { onsets[1] };
            egress.offer(i * TICK, tone_from(i * TICK, 1920, onset));
        }
        assert_eq!(egress.dropped(), 0);
        drop(egress);
        handle.join().unwrap();
        // The receiver: unwrap the 32-bit stamp around 0, decode in order,
        // restart the decoder on a discontinuity (a new run).
        let mut packets = Vec::new();
        while let Some(sample) = feed.pop() {
            let raw = i64::from(sample.rtp_timestamp);
            packets.push((
                if raw >= 1 << 31 { raw - (1 << 32) } else { raw },
                sample.data,
            ));
        }
        let first_stamp = packets[0].0;
        let mut timeline: Vec<f64> = vec![0.0; usize::try_from(15 * TICK - first_stamp).unwrap()];
        let mut decoder = None;
        let mut next = None;
        let mut runs = 0;
        for (stamp, data) in &packets {
            if next != Some(*stamp) {
                decoder = Some(
                    multiview_ffmpeg::OpusDecoder::new(multiview_core::time::Rational::new(
                        1, 48_000,
                    ))
                    .unwrap(),
                );
                runs += 1;
            }
            let dec = decoder.as_mut().unwrap();
            dec.push(data, Some(*stamp)).unwrap();
            let mut at = *stamp;
            while let Some(block) = dec.receive_block().unwrap() {
                for pair in block.interleaved.chunks(2) {
                    if let Some(slot) = usize::try_from(at - first_stamp)
                        .ok()
                        .and_then(|i| timeline.get_mut(i))
                    {
                        *slot = f64::from(pair[0]);
                    }
                    at += 1;
                }
            }
            next = Some(stamp + 960);
        }
        assert_eq!(runs, 2, "the gap restarts the encoder once");
        let mut offsets = Vec::new();
        for (onset, from) in onsets.iter().zip([0, 7 * TICK]) {
            let heard = (usize::try_from(from - first_stamp).unwrap()..timeline.len())
                .find(|&i| timeline[i].abs() > 0.1)
                .map(|i| i64::try_from(i).unwrap() + first_stamp)
                .unwrap();
            offsets.push(heard - onset);
        }
        let ms: Vec<f64> = offsets.iter().map(|o| *o as f64 / 48.0).collect();
        eprintln!(
            "first stamp {first_stamp} (timeline frame of the run start: 0); \
             onset offset at start {} samples ({:.2} ms), after a restart {} samples ({:.2} ms)",
            offsets[0], ms[0], offsets[1], ms[1]
        );
        // The rising tone crosses 0.1 within a quarter period (12 samples)
        // of its onset; Opus may smear it by a few more.
        for o in &offsets {
            assert!(
                (0..=48).contains(o),
                "within 1 ms of the frame: {offsets:?}"
            );
        }
        assert!(
            (offsets[1] - offsets[0]).abs() <= 8,
            "a restart adds no offset: {offsets:?}"
        );
    }
}
