//! The cast sink: what the output's sink thread does with each packet.
//!
//! [`CastRunner`] is a plain state machine over [`CastInput`] values so it is
//! testable without an encoder; [`run_cast_sink`] is the thread body that
//! pulls the binding's packets and feeds it.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_ffmpeg::{EncodedPacket, StreamKind};

use multiview_core::time::Rational;
use multiview_output::hls::cast::{
    AudioUnit, CastAudioRendition, CastPackager, CastPackagerConfig, CastVideoConfig, VideoUnit,
};
use multiview_output::hls::{SubtitleFeedReceiver, SubtitleRendition};
use multiview_output::SharedEpoch;

use super::ring::{Preroll, PrerollRing, RingKind, RingPacket};
use super::{
    claim_cast_dir, purge_owned, unix_nanos, unlink_failed, CastGate, CAST_WINDOW, PREROLL_BYTES,
    PREROLL_NANOS,
};
use crate::binding_delivery::LeasedPacket;

/// The least time between two packager restarts after an error.
const RESTART_INTERVAL: Duration = Duration::from_secs(1);

/// Which elementary stream a packet handed to the runner belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CastInputKind {
    /// An H.264 access unit of the output's video rendition.
    Video,
    /// An AAC frame of the audio rendition with this index (#418).
    Audio(usize),
}

/// One packet for the cast sink (borrowed from the delivery lease).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CastInput<'a> {
    pub(crate) kind: CastInputKind,
    pub(crate) pts: i64,
    pub(crate) dts: i64,
    /// The access unit is an IDR (video only).
    pub(crate) keyframe: bool,
    /// The delivery reported a decoder-configuration change at this packet
    /// (a routing take moved the output onto another encoder).
    pub(crate) config_changed: bool,
    pub(crate) data: &'a [u8],
}

/// What a cast sink needs besides its packets.
#[derive(Debug, Clone)]
pub(crate) struct CastSetup {
    /// The output's config id.
    pub(crate) id: String,
    /// The directory the stream is written to.
    pub(crate) dir: PathBuf,
    /// The activation gate shared with the control plane.
    pub(crate) gate: Arc<CastGate>,
    /// The pipeline's outbound epoch (`EXT-X-PROGRAM-DATE-TIME`).
    pub(crate) epoch: SharedEpoch,
    /// The video rendition, from the opened encoder.
    pub(crate) video: CastVideoConfig,
    /// The audio renditions, in order (empty = video only). Rendition 0 is
    /// the `DEFAULT=YES` one.
    pub(crate) audio: Vec<CastAudioRendition>,
    /// Which audio packets feed which rendition (#418).
    pub(crate) audio_routes: CastAudioRoutes,
    /// The `WebVTT` subtitle renditions, one per subtitle slot (#418).
    pub(crate) subtitles: Vec<SubtitleRendition>,
    /// The subtitle cue feed (the bake consumer's sampler is the sender).
    /// The same receiver goes to every packager generation; while none runs
    /// the runner drains and discards it (bounded per call).
    pub(crate) subtitle_feed: Option<Arc<SubtitleFeedReceiver>>,
    /// Target segment duration, nanoseconds (`[cast] segment_ms`).
    pub(crate) segment_ns: i64,
}

/// Which delivered audio stream feeds which audio rendition of a cast
/// stream: built once per run from the output's audio selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CastAudioRoutes {
    /// The rendition of the program audio ([`StreamKind::Audio`]), when it
    /// is selected.
    pub(crate) program: Option<usize>,
    /// `tracks[i]` = the rendition of discrete track `i`
    /// ([`StreamKind::AudioTrack`]`(i)`), when it is selected.
    pub(crate) tracks: Vec<Option<usize>>,
}

impl CastAudioRoutes {
    /// The rendition a packet of stream `kind` feeds; `None` = not carried.
    pub(crate) fn rendition(&self, kind: StreamKind) -> Option<usize> {
        match kind {
            StreamKind::Audio => self.program,
            StreamKind::AudioTrack(index) => self.tracks.get(usize::from(index)).copied().flatten(),
            _ => None,
        }
    }
}

/// See the module docs.
pub(crate) struct CastRunner {
    setup: CastSetup,
    ring: PrerollRing,
    packager: Option<CastPackager>,
    /// The gate generation being served (0 = no stream).
    serving: u64,
    /// The gate's dropped-packet count this runner has accounted for.
    seen_dropped: u64,
    /// After an error: when the next packager may start.
    retry_at: Option<Instant>,
    /// An error of the current activation was logged already.
    error_logged: bool,
    restarts: u64,
}

impl CastRunner {
    pub(crate) fn new(setup: CastSetup) -> Self {
        let audio_tbs: Vec<Rational> = setup
            .audio
            .iter()
            .map(|rendition| rendition.config.time_base)
            .collect();
        let ring = PrerollRing::new(
            setup.video.time_base,
            audio_tbs,
            PREROLL_NANOS,
            PREROLL_BYTES,
        );
        let seen_dropped = setup.gate.dropped_packets();
        Self {
            setup,
            ring,
            packager: None,
            serving: 0,
            seen_dropped,
            retry_at: None,
            error_logged: false,
            restarts: 0,
        }
    }

    /// Packager restarts after an error so far.
    pub(crate) const fn restarts(&self) -> u64 {
        self.restarts
    }

    /// Handle one packet. Never waits on anything but this thread's own
    /// disk writes.
    pub(crate) fn handle(&mut self, input: CastInput<'_>, now: Instant) {
        self.handle_at(input, now, unix_nanos());
    }

    /// [`Self::handle`] with the wall clock of the packet's arrival given
    /// (`unix_ns`, Unix nanoseconds).
    pub(crate) fn handle_at(&mut self, input: CastInput<'_>, now: Instant, unix_ns: i64) {
        // No stream: the cues offered meanwhile are dropped, never kept.
        self.discard_cues();
        let gate = Arc::clone(&self.setup.gate);
        if gate.is_disabled() {
            return;
        }
        // Packets this sink did not receive: what is buffered no longer
        // joins what comes next, and an open stream declares the gap.
        let dropped = gate.dropped_packets();
        if dropped != self.seen_dropped {
            self.seen_dropped = dropped;
            self.ring.clear();
            if let Some(packager) = self.packager.as_mut() {
                packager.note_gap();
            }
        }
        let Some((generation, preroll)) = gate.activation() else {
            if self.serving != 0 {
                self.stop_stream();
            }
            self.buffer(input, unix_ns);
            return;
        };
        if generation != self.serving {
            // A new activation (also right after a deactivation this thread
            // has not seen yet): a new stream with new file names.
            self.stop_stream();
            self.serving = generation;
            self.error_logged = false;
            self.retry_at = None;
            gate.set_error(None);
            let buffered = if preroll {
                self.ring.take()
            } else {
                self.ring.clear();
                Preroll::default()
            };
            self.start_packager(buffered.wall_anchor, now);
            for packet in &buffered.packets {
                if !self.feed(ring_input(packet), now) {
                    break;
                }
            }
        } else if self.packager.is_none()
            && input.kind == CastInputKind::Video
            && input.keyframe
            && self.retry_at.is_some_and(|at| now >= at)
        {
            // After an error: a new generation (new file names) at a
            // keyframe, at most once per `RESTART_INTERVAL`.
            self.start_packager(None, now);
        }
        self.feed(input, now);
    }

    /// While no packager runs, drain the subtitle feed and drop what it
    /// held: cues offered with no stream are never kept (one bounded,
    /// non-blocking batch per call, at most the feed's capacity).
    fn discard_cues(&self) {
        if self.packager.is_some() {
            return;
        }
        if let Some(feed) = self.setup.subtitle_feed.as_ref() {
            drop(feed.drain());
        }
    }

    /// No packet arrived for a while: honour a deactivation anyway, so a
    /// stopped cast leaves no files behind while the feed is quiet.
    pub(crate) fn poll(&mut self) {
        if self.serving != 0 && self.setup.gate.activation().is_none() {
            self.stop_stream();
        }
        self.discard_cues();
    }

    /// End of run: close the stream and remove its files.
    pub(crate) fn finish(&mut self) {
        self.stop_stream();
        if !self.setup.gate.is_disabled() {
            // Best effort: the run is over and nothing more is written.
            let _ = purge_owned(&self.setup.dir, &self.setup.id);
        }
        self.setup.gate.end();
    }

    fn buffer(&mut self, input: CastInput<'_>, unix_ns: i64) {
        let packet = RingPacket {
            kind: match input.kind {
                CastInputKind::Video => RingKind::Video,
                CastInputKind::Audio(rendition) => RingKind::Audio(rendition),
            },
            pts: input.pts,
            dts: input.dts,
            keyframe: input.keyframe,
            config_changed: input.config_changed,
            data: input.data.to_vec(),
        };
        match input.kind {
            CastInputKind::Video => self.ring.push_video(packet, unix_ns),
            CastInputKind::Audio(_) => self.ring.push_audio(packet),
        }
    }

    fn stop_stream(&mut self) {
        self.packager = None;
        if self.serving != 0 {
            // A fresh generation no file carries first (#418 review r7).
            self.setup.gate.install_no_files();
            let _ = self.purge_or_disable();
        }
        self.serving = 0;
    }

    /// Remove the stream files; when any packager-named file is left (an
    /// unlink failed, or the directory has more entries than one bounded
    /// scan visits) the output is DISABLED for the run (#418 review r7
    /// INV418-R7-1): no new generation is ever written, so undeletable
    /// files cannot accumulate across restarts and no purge rescans them.
    /// Returns whether the output is still usable.
    fn purge_or_disable(&mut self) -> bool {
        let gate = &self.setup.gate;
        if gate.is_disabled() {
            return false;
        }
        if purge_owned(&self.setup.dir, &self.setup.id) {
            return true;
        }
        let reason = unlink_failed(&self.setup.id, &self.setup.dir);
        tracing::warn!(output = %self.setup.id, %reason, "cast output disabled for this run");
        gate.disable(reason);
        self.packager = None;
        self.serving = 0;
        self.retry_at = None;
        false
    }

    fn start_packager(&mut self, wall_anchor: Option<(i64, i64)>, now: Instant) {
        let gate = Arc::clone(&self.setup.gate);
        // #418 review r7: a FRESH file generation, installed in the gate
        // BEFORE any file of it is written (the status reports only it).
        let Some(generation) = gate.install_files(self.serving) else {
            // Another activation replaced this one meanwhile: the next
            // packet starts that one.
            return;
        };
        #[cfg(test)]
        gate.run_transition_hook();
        // The directory may have changed since the run was built: nothing is
        // written into a directory that is not (or no longer) this output's.
        if let Err(reason) = claim_cast_dir(&self.setup.dir, &self.setup.id) {
            tracing::warn!(output = %self.setup.id, %reason, "cast output disabled for this run");
            gate.disable(reason);
            self.serving = 0;
            return;
        }
        let config = CastPackagerConfig {
            dir: self.setup.dir.clone(),
            generation,
            window: CAST_WINDOW,
            target_segment_ns: self.setup.segment_ns,
            video: self.setup.video.clone(),
            audio: self.setup.audio.clone(),
            subtitles: self.setup.subtitles.clone(),
            subtitle_feed: self.setup.subtitle_feed.clone(),
            epoch: Some(self.setup.epoch.clone()),
            wall_anchor,
        };
        match CastPackager::new(config) {
            Ok(packager) => self.packager = Some(packager),
            Err(error) => self.fail(&error.to_string(), now),
        }
    }

    /// Feed one packet to the open packager. Returns `false` when there is
    /// none (or it just failed).
    fn feed(&mut self, input: CastInput<'_>, now: Instant) -> bool {
        let Some(packager) = self.packager.as_mut() else {
            return false;
        };
        #[cfg(test)]
        self.setup.gate.run_test_hook();
        let result = match input.kind {
            CastInputKind::Video => packager.push_video(VideoUnit {
                pts: input.pts,
                dts: input.dts,
                keyframe: input.keyframe,
                config_changed: input.config_changed,
                data: input.data,
            }),
            CastInputKind::Audio(rendition) => packager.push_audio(
                rendition,
                AudioUnit {
                    pts: input.pts,
                    data: input.data,
                },
            ),
        };
        match result {
            Ok(()) => {
                let progress = packager.published();
                self.setup.gate.publish_progress(
                    progress.video_segments,
                    progress.audio_segments,
                    progress.master,
                );
                true
            }
            Err(error) => {
                self.fail(&error.to_string(), now);
                false
            }
        }
    }

    /// The packager failed: drop it and its files; a new generation starts
    /// at a keyframe after [`RESTART_INTERVAL`]. When its files cannot all
    /// be removed the output is disabled instead (no restart).
    fn fail(&mut self, reason: &str, now: Instant) {
        if !self.error_logged {
            self.error_logged = true;
            tracing::warn!(
                output = %self.setup.id,
                error = reason,
                "cast stream failed; restarting it at the next keyframe"
            );
        }
        self.packager = None;
        // #418 review r7: a fresh generation no file carries, installed
        // first, so none of the failed packager's files is served from now.
        self.setup.gate.install_no_files();
        #[cfg(test)]
        self.setup.gate.run_transition_hook();
        if !self.purge_or_disable() {
            return;
        }
        self.restarts = self.restarts.saturating_add(1);
        self.setup.gate.set_error(Some(reason.to_owned()));
        self.setup.gate.note_restart();
        self.retry_at = Some(now + RESTART_INTERVAL);
    }
}

fn ring_input(packet: &RingPacket) -> CastInput<'_> {
    CastInput {
        kind: match packet.kind {
            RingKind::Video => CastInputKind::Video,
            RingKind::Audio(rendition) => CastInputKind::Audio(rendition),
        },
        pts: packet.pts,
        dts: packet.dts,
        keyframe: packet.keyframe,
        config_changed: packet.config_changed,
        data: &packet.data,
    }
}

/// How long the sink thread waits for a packet before it re-reads the gate.
const IDLE_POLL: Duration = Duration::from_millis(200);

/// What a finished cast sink reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CastSinkReport {
    /// Packets received from the delivery binding.
    pub(crate) packets: usize,
    /// Packager restarts after an error.
    pub(crate) restarts: u64,
    /// The sink panicked and the output was disabled for the run.
    pub(crate) panicked: bool,
}

/// The body of a cast output's sink thread: pull the binding's packets until
/// the run ends and feed the [`CastRunner`].
///
/// This is the only place a cast output touches the disk. A panic in the
/// packager path is caught here: the output is disabled for the run, its
/// packets are discarded from then on, and the thread ends normally, so the
/// run and every other output are unaffected.
///
/// `is_idr` tells whether a video packet is a decoder-ready random-access
/// point of the opened encoder (a keyframe flag alone is not enough).
pub(crate) fn run_cast_sink(
    setup: CastSetup,
    rx: &Receiver<LeasedPacket>,
    is_idr: &dyn Fn(&EncodedPacket) -> bool,
) -> CastSinkReport {
    let gate = Arc::clone(&setup.gate);
    let id = setup.id.clone();
    let dir = setup.dir.clone();
    let routes = setup.audio_routes.clone();
    let mut runner = CastRunner::new(setup);
    let mut report = CastSinkReport {
        packets: 0,
        restarts: 0,
        panicked: false,
    };
    // The lease the last packet came from (identity only), to report a
    // decoder-configuration change once per delivered window.
    let mut last_lease = std::sync::Weak::new();
    let mut config_change_pending = false;
    loop {
        let leased = match rx.recv_timeout(IDLE_POLL) {
            Ok(leased) => leased,
            Err(RecvTimeoutError::Timeout) => {
                if !report.panicked {
                    runner.poll();
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        report.packets = report.packets.saturating_add(1);
        if report.panicked {
            continue;
        }
        let lease = Arc::downgrade(&leased.permit);
        if !last_lease.ptr_eq(&lease) {
            last_lease = lease;
            config_change_pending |= leased.permit.decoder_config_changed();
        }
        let packet = &leased.packet;
        let kind = match packet.kind() {
            StreamKind::Video => CastInputKind::Video,
            // An unselected audio stream (and any future stream kind) is
            // not carried.
            other => match routes.rendition(other) {
                Some(rendition) => CastInputKind::Audio(rendition),
                None => continue,
            },
        };
        let (Some(data), Some(pts)) = (packet.payload(), packet.pts()) else {
            continue;
        };
        let video = kind == CastInputKind::Video;
        let input = CastInput {
            kind,
            pts,
            dts: packet.dts().unwrap_or(pts),
            keyframe: video && is_idr(packet),
            config_changed: video && std::mem::take(&mut config_change_pending),
            data,
        };
        let step = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            runner.handle(input, Instant::now());
        }));
        if step.is_err() {
            report.panicked = true;
            let reason = format!(
                "cast output {id:?}: its packager stopped on an internal error; restart the \
                 engine to use this output again"
            );
            tracing::error!(output = %id, "cast sink panicked; this output is disabled for the run");
            gate.disable(reason);
            // The runner is not touched again; its stream files go now
            // (best effort: the output is disabled already).
            let _ = purge_owned(&dir, &id);
        }
    }
    report.restarts = runner.restarts();
    if report.panicked {
        gate.end();
    } else {
        runner.finish();
    }
    report
}
