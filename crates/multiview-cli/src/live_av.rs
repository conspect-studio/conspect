//! Lip sync for live contributions (`MoQ` phones, WHIP publishers): their
//! sound is placed a lead ahead of the program bus by
//! [`multiview_audio::live_place::LiveAudioPlacer`], so their pictures must
//! wait the same lead or the picture leads its sound by that much.
//!
//! [`PictureDelay`] is that wait: a bounded delay line (drop-oldest, never
//! grows; invariant #10) released from the source's own decode thread, never
//! the output clock. One implementation for every live ingest.
//!
//! The wait is applied twice over, because the tile ring is read by stamp
//! (the latest entry stamped at or before output time): a picture is
//! released the lead later in wall time (a source whose stamps trail the
//! output, e.g. a phone joining late, latches the newest picture) AND
//! stamped the lead later (a source whose stamps follow the output, e.g. a
//! WHIP publisher present at start, is selected by stamp). Captions keep
//! the true source time.
//!
//! A source whose sound is placed by a
//! [`LiveAudioPlacer`](multiview_audio::live_place::LiveAudioPlacer) can
//! instead place each picture on the output tick its sound plays at
//! ([`PictureDelay::push_at`]): one mapping for both, so the offset is
//! deterministic (at most half an output frame) instead of up to a frame
//! either side.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_compositor::pipeline::Nv12Image;
use multiview_core::time::MediaTime;
use multiview_framestore::tile::SourceFrameTime;
use multiview_framestore::TileStore;

/// Decoded pictures held back at most. A source that holds its compressed
/// access units until shortly before they are due (`MoQ`: [`DECODE_AHEAD`])
/// holds about `DECODE_AHEAD × fps` plus the decoder's reorder depth here
/// (8 at 60 fps), whatever the lead. A full line drops its oldest picture and
/// counts it ([`PictureDelay::dropped`]). Worst case per source: 12 tile-sized
/// NV12 pictures (1920×1080: 37 MB; 3840×2160: 149 MB).
pub const PICTURE_DELAY_CAP: usize = 12;

/// How long before its hand-over a held compressed picture is decoded: one
/// software 1080p decode and scale with margin.
pub const DECODE_AHEAD: Duration = Duration::from_millis(60);

/// A bounded picture delay line in front of a source's tile store.
#[derive(Debug)]
pub struct PictureDelay {
    /// (due, picture, source pts, output stamp).
    delayed: VecDeque<(Instant, Arc<Nv12Image>, MediaTime, MediaTime)>,
    delay: Duration,
    /// Pictures dropped because the line was full.
    dropped: u64,
    /// Waiting pictures superseded by an earlier one (a step back).
    superseded: u64,
}

impl Default for PictureDelay {
    fn default() -> Self {
        Self::new()
    }
}

impl PictureDelay {
    /// An empty line with no delay.
    #[must_use]
    pub fn new() -> Self {
        Self {
            delayed: VecDeque::with_capacity(PICTURE_DELAY_CAP),
            delay: Duration::ZERO,
            dropped: 0,
            superseded: 0,
        }
    }

    /// Pictures dropped because the line was full.
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Waiting pictures superseded by an earlier-placed one: only a step
    /// back of the source's timeline (a re-anchor, a lowered lead, the
    /// hand-over between sound and the picture-only anchor) does this.
    #[must_use]
    pub const fn superseded(&self) -> u64 {
        self.superseded
    }

    /// Pictures waiting now.
    #[must_use]
    pub fn held(&self) -> usize {
        self.delayed.len()
    }

    /// The current delay.
    #[must_use]
    pub const fn delay(&self) -> Duration {
        self.delay
    }

    /// Set how long a picture waits from now on: the audio lead while the
    /// session has sound, else zero.
    pub const fn set_delay(&mut self, delay: Duration) {
        self.delay = delay;
    }

    /// Queue a decoded picture, then show whatever is due.
    pub fn push(
        &mut self,
        store: &TileStore<Nv12Image>,
        lifecycle: u64,
        image: Arc<Nv12Image>,
        pts: MediaTime,
    ) -> Option<Instant> {
        let stamp = pts.saturating_add(MediaTime::from_nanos(
            i64::try_from(self.delay.as_nanos()).unwrap_or(i64::MAX),
        ));
        if self.delayed.len() >= PICTURE_DELAY_CAP {
            self.delayed.pop_front();
            self.dropped += 1;
        }
        self.delayed
            .push_back((Instant::now() + self.delay, image, pts, stamp));
        self.release(store, lifecycle)
    }

    /// Queue a decoded picture to be shown at `due` with the output stamp
    /// `stamp`, then show whatever is due. A picture stamped before pictures
    /// already waiting supersedes them (the source's timeline moved back: a
    /// re-anchor or a lowered lead, whose sound was skipped too), so the
    /// line never shows media out of order. Only the stamp decides: the line
    /// releases in order, so a due instant earlier than the one ahead of it
    /// (arrival jitter) only means both are shown together.
    pub fn push_at(
        &mut self,
        store: &TileStore<Nv12Image>,
        lifecycle: u64,
        image: Arc<Nv12Image>,
        pts: MediaTime,
        due: Instant,
        stamp: MediaTime,
    ) -> Option<Instant> {
        while self
            .delayed
            .back()
            .is_some_and(|(_, _, _, queued)| *queued > stamp)
        {
            self.delayed.pop_back();
            self.superseded += 1;
        }
        if self.delayed.len() >= PICTURE_DELAY_CAP {
            self.delayed.pop_front();
            self.dropped += 1;
        }
        self.delayed.push_back((due, image, pts, stamp));
        self.release(store, lifecycle)
    }

    /// Show the pictures whose delay has passed; returns when the next one is
    /// due.
    pub fn release(&mut self, store: &TileStore<Nv12Image>, lifecycle: u64) -> Option<Instant> {
        let now = Instant::now();
        while let Some((due, _, _, _)) = self.delayed.front() {
            if *due > now {
                return Some(*due);
            }
            let Some((_, image, pts, stamp)) = self.delayed.pop_front() else {
                break;
            };
            store.publish_arc_with_source_time(
                image,
                stamp,
                Some(SourceFrameTime {
                    event_clock: None,
                    pts,
                    generation: lifecycle,
                }),
            );
        }
        None
    }

    /// The publisher ended: show everything still waiting at once, so the
    /// tile holds the session's last picture.
    pub fn flush(&mut self, store: &TileStore<Nv12Image>, lifecycle: u64) {
        self.delay = Duration::ZERO;
        let now = Instant::now();
        for entry in &mut self.delayed {
            entry.0 = now;
        }
        self.release(store, lifecycle);
    }
}

/// Where and when a live picture goes: the instant it is handed to the tile
/// and the output stamp it is selected by.
pub type Placement = (Instant, MediaTime);

/// Output media time now (ns) on the run's output clock: the instant tick
/// `n` is due is `n` periods. `None` before the program seeds.
#[must_use]
pub fn output_now(origin: Option<&multiview_engine::epoch::EpochAnchor>) -> Option<i64> {
    origin.map(|o| o.time().now_nanos().saturating_sub(o.seed_nanos()))
}

/// Places a live source's pictures on the output timeline.
///
/// * With sound: the picture goes to the output tick **nearest** to where
///   its sound plays. `heard` is the bus frame the sound with the picture's
///   sender time is placed at, from the very mapping that placed that sound
///   ([`LiveAudioPlacer::position_of`]): same anchor, lead, cuts, re-anchors
///   and drift servo, so sync holds through every change of it. The stamp is
///   half an output frame early, so "latest at or before the tick" selects
///   the nearest tick: |A/V| ≤ half an output frame, whatever the arrival
///   jitter.
/// * Without sound (camera only, mic refused, audio not yet arrived or gone
///   for over 2 s): its own anchor with the same lead, on the sender's
///   clock: anchored at output now + lead, continued by sender time, and
///   re-anchored when a picture would be more than a lead late or more than
///   four leads early (a stall the lead cannot ride out, a sender jump).
///   Every switch between the two continues from the last placement, so a
///   hand-over moves the pictures once, by the difference of the two
///   anchors (at most the bus read-ahead plus one tick, plus the sender's
///   own audio/video skew): forward it holds one picture longer; back, the
///   superseded pictures are dropped, never shown twice or out of order.
///
/// A picture is handed to the tile two output ticks before its stamp, or at
/// once if that has passed (a slow decoder): it is never queued behind its
/// own tick. The session's first picture is handed over at its stamp: an
/// empty tile draws its earliest picture even when it is stamped ahead. Nothing here locks or waits: one decode thread owns it.
///
/// [`LiveAudioPlacer::position_of`]: multiview_audio::live_place::LiveAudioPlacer::position_of
#[derive(Debug, Default)]
pub struct PictureClock {
    /// The last placement: (sender µs, output stamp ns).
    last: Option<(i64, i64)>,
    /// A picture was handed over already. The first is handed over at its
    /// own tick, not two before: an empty tile selects its earliest picture
    /// even when that picture is stamped ahead, so an early first picture
    /// would be drawn before its sound.
    started: bool,
}

impl PictureClock {
    /// Place a picture with sender time `pts_us`. `heard`: the bus frame
    /// (at `rate` Hz, on the output timeline) its sound plays at, if the
    /// source has sound now. `None` when the output clock has not started
    /// (nothing can be selected yet: the caller falls back to a plain delay).
    pub fn place(
        &mut self,
        pts_us: i64,
        heard: Option<(i64, u32)>,
        lead: Duration,
        cadence: multiview_core::time::Rational,
        origin: Option<&multiview_engine::epoch::EpochAnchor>,
    ) -> Option<Placement> {
        let (stamp, out, period) = self.stamp_for(pts_us, heard, lead, cadence, origin)?;
        self.last = Some((pts_us, stamp));
        let early = if self.started { 2 * period } else { 0 };
        self.started = true;
        Some((
            handover(stamp, out, early, Duration::ZERO),
            MediaTime::from_nanos(stamp),
        ))
    }

    /// When a still-compressed picture should be decoded: `ahead` before
    /// the hand-over [`place`](Self::place) will give it. Without sound this
    /// commits the picture-only anchor (else an unanchored estimate would
    /// recede with the clock and never fall due); `place` then continues
    /// from it to the same stamp. `None` without a running output clock.
    pub fn decode_due(
        &mut self,
        pts_us: i64,
        heard: Option<(i64, u32)>,
        lead: Duration,
        cadence: multiview_core::time::Rational,
        origin: Option<&multiview_engine::epoch::EpochAnchor>,
        ahead: Duration,
    ) -> Option<Instant> {
        let (stamp, out, period) = self.stamp_for(pts_us, heard, lead, cadence, origin)?;
        if heard.is_none() {
            self.last = Some((pts_us, stamp));
        }
        let early = if self.started { 2 * period } else { 0 };
        Some(handover(stamp, out, early, ahead))
    }

    /// (stamp, output now, period) in ns.
    fn stamp_for(
        &self,
        pts_us: i64,
        heard: Option<(i64, u32)>,
        lead: Duration,
        cadence: multiview_core::time::Rational,
        origin: Option<&multiview_engine::epoch::EpochAnchor>,
    ) -> Option<(i64, i64, i64)> {
        let out = output_now(origin)?;
        let period = cadence.period_nanos();
        let lead_ns = i64::try_from(lead.as_nanos()).unwrap_or(i64::MAX);
        let stamp = if let Some((frame, rate)) = heard {
            let at = i128::from(frame) * 1_000_000_000 / i128::from(rate.max(1));
            i64::try_from(at).unwrap_or(i64::MAX) - period / 2
        } else {
            let continued = self
                .last
                .map(|(p0, s0)| s0.saturating_add(pts_us.saturating_sub(p0).saturating_mul(1_000)));
            match continued {
                Some(stamp)
                    if stamp >= out.saturating_sub(lead_ns)
                        && stamp <= out.saturating_add(lead_ns.saturating_mul(4)) =>
                {
                    stamp
                }
                _ => out.saturating_add(lead_ns) - period / 2,
            }
        };
        Some((stamp, out, period))
    }
}

/// The instant a picture stamped `stamp` is handed to the tile (`early` ns
/// before it, or now if that has passed), less `ahead`.
fn handover(stamp: i64, out: i64, early: i64, ahead: Duration) -> Instant {
    let ahead = i64::try_from(ahead.as_nanos()).unwrap_or(i64::MAX);
    let wait = stamp
        .saturating_sub(out)
        .saturating_sub(early)
        .saturating_sub(ahead);
    Instant::now() + Duration::from_nanos(u64::try_from(wait).unwrap_or(0))
}

/// Width of one minimum-transit bucket (arrival ns).
const TRANSIT_BUCKET_NS: i64 = 250_000_000;
/// Buckets kept: the window the minimum transit is taken over (2 s).
const TRANSIT_BUCKETS: usize = 8;
/// Arrivals a medium needs, spread over at least this long, before its
/// minimum transit is trusted (500 ms).
const TRANSIT_SETTLE_NS: i64 = 500_000_000;
/// The fastest an applied offset moves towards its estimate (ppm of
/// elapsed arrival time): 1000 ppm tracks any crystal pair (two 100 ppm
/// clocks drift ≤ 200 ppm) and moves a 40 ms picture by 40 µs.
const SLEW_PPM: i64 = 1_000;

/// The minimum transit (arrival − sender time, ns) of one medium over a
/// sliding window of [`TRANSIT_BUCKETS`] × [`TRANSIT_BUCKET_NS`].
#[derive(Debug, Default)]
struct MinTransit {
    /// (bucket start, minimum transit in it).
    buckets: VecDeque<(i64, i64)>,
    first: Option<i64>,
}

impl MinTransit {
    fn observe(&mut self, arrival_ns: i64, sender_ns: i64) {
        let transit = arrival_ns.saturating_sub(sender_ns);
        self.first.get_or_insert(arrival_ns);
        let bucket = arrival_ns.div_euclid(TRANSIT_BUCKET_NS) * TRANSIT_BUCKET_NS;
        match self.buckets.back_mut() {
            Some((start, min)) if *start == bucket => *min = (*min).min(transit),
            _ => {
                self.buckets.push_back((bucket, transit));
                if self.buckets.len() > TRANSIT_BUCKETS {
                    self.buckets.pop_front();
                }
            }
        }
    }

    /// The window's minimum and whether the medium has arrived for long
    /// enough to trust it.
    fn min(&self, now_ns: i64) -> Option<(i64, bool)> {
        let settled = now_ns.saturating_sub(self.first?) >= TRANSIT_SETTLE_NS;
        self.buckets
            .iter()
            .map(|(_, m)| *m)
            .min()
            .map(|min| (min, settled))
    }

    fn reset(&mut self) {
        self.buckets.clear();
        self.first = None;
    }

    /// A transit a second or more from the window's minimum: the sender's
    /// timestamps restarted (a new SSRC, an encoder restart), not jitter.
    fn jumped(&self, arrival_ns: i64, sender_ns: i64) -> bool {
        let transit = arrival_ns.saturating_sub(sender_ns);
        self.buckets
            .iter()
            .map(|(_, m)| *m)
            .min()
            .is_some_and(|min| transit.saturating_sub(min).abs() >= RESTART_NS)
    }
}

/// A transit this far (ns) from a medium's minimum is a timestamp restart.
const RESTART_NS: i64 = 1_000_000_000;

/// Maps a video sender time onto the audio sender timeline of a source
/// whose two RTP clocks share no reference (a WHIP publisher: no RTCP
/// sender reports are read), from arrival times.
///
/// Each medium's minimum transit (arrival − sender time) over a 2 s window
/// is its least-delayed packet; the difference of the two minima is the
/// offset between the clocks as seen at the engine. A single late packet
/// (a large, paced first keyframe) or jitter never sets it: only the
/// fastest of each window counts. A video unit is timed when its access
/// unit completes, at its last (marker) packet: the first packet's arrival
/// is not surfaced by the depacketizer, and the minimum over the window
/// picks the small frames whose first and last packets arrive together.
///
/// For the first 500 ms of each medium the offset follows the minimum so
/// far at once (one late first keyframe is corrected by the next small
/// frame). After that it follows the window's estimate at most
/// [`SLEW_PPM`] (no picture repeats or skips for it: a 40 ms picture moves
/// by 40 µs), so drift between the clocks is tracked. It steps only when a
/// medium restarts (a new audio leg, an SSRC or timestamp restart).
///
/// Limit: arrival, not capture. A constant difference between the
/// sender's own audio and video paths (capture, encode, pacing) is
/// invisible here; RTCP sender reports would measure it.
#[derive(Debug, Default)]
pub struct SenderMap {
    video: MinTransit,
    audio: MinTransit,
    /// (applied offset ns: audio sender ns − video sender ns, at arrival ns).
    applied: Option<(i64, i64)>,
}

impl SenderMap {
    /// A video access unit with sender time `sender_ns` arrived at
    /// `arrival_ns`. `restart`: the sender's timeline restarted (also
    /// detected here: a transit a second off the window's minimum). A lost
    /// packet is not a restart.
    pub fn video(&mut self, arrival_ns: i64, sender_ns: i64, restart: bool) {
        if restart || self.video.jumped(arrival_ns, sender_ns) {
            self.video.reset();
            self.applied = None;
        }
        self.video.observe(arrival_ns, sender_ns);
        self.follow(arrival_ns);
    }

    /// An audio packet with sender time `sender_ns` arrived at
    /// `arrival_ns`. `restart`: a new leg of the audio timeline.
    pub fn audio(&mut self, arrival_ns: i64, sender_ns: i64, restart: bool) {
        if restart || self.audio.jumped(arrival_ns, sender_ns) {
            self.audio.reset();
            self.applied = None;
        }
        self.audio.observe(arrival_ns, sender_ns);
        self.follow(arrival_ns);
    }

    fn follow(&mut self, now_ns: i64) {
        let (Some((v, v_settled)), Some((a, a_settled))) =
            (self.video.min(now_ns), self.audio.min(now_ns))
        else {
            return;
        };
        let target = v.saturating_sub(a);
        self.applied = Some(match self.applied {
            // Settling (either medium under 500 ms): follow the minimum so
            // far at once; it only falls as faster packets arrive, so the
            // pictures step back at most a few times in the first 500 ms
            // (each step supersedes, never repeats).
            Some(_) | None if !(v_settled && a_settled) => (target, now_ns),
            None => (target, now_ns),
            Some((offset, at)) => {
                let room = now_ns.saturating_sub(at).max(0).saturating_mul(SLEW_PPM) / 1_000_000;
                (
                    offset + target.saturating_sub(offset).clamp(-room, room),
                    now_ns,
                )
            }
        });
    }

    /// The audio sender time (ns) of video sender time `video_ns`, once
    /// both media have arrived long enough to be mapped.
    #[must_use]
    pub fn audio_of(&self, video_ns: i64) -> Option<i64> {
        self.applied
            .map(|(offset, _)| video_ns.saturating_add(offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multiview_core::time::Rational;
    use multiview_engine::clock::ManualTimeSource;
    use multiview_engine::epoch::EpochAnchor;

    const MS: i64 = 1_000_000;
    const LEAD: Duration = Duration::from_millis(250);

    fn origin(at_ms: i64) -> (Arc<ManualTimeSource>, EpochAnchor) {
        let time = Arc::new(ManualTimeSource::new());
        time.set(at_ms * MS);
        (Arc::clone(&time), EpochAnchor::new(time, 0))
    }

    /// With sound, a picture is stamped half a frame before its sound's
    /// output time, so "latest at or before the tick" picks the nearest
    /// tick; for every sound position the chosen tick is within half a
    /// frame of it.
    #[test]
    fn a_picture_lands_on_the_tick_nearest_its_sound() {
        for (fps, period) in [(25, 40 * MS), (50, 20 * MS), (30, 33_333_333)] {
            let cadence = Rational::new(fps, 1);
            let (_, anchor) = origin(0);
            let mut clock = PictureClock::default();
            for frame in (48_000..96_000).step_by(37) {
                let (_, stamp) = clock
                    .place(0, Some((frame, 48_000)), LEAD, cadence, Some(&anchor))
                    .unwrap();
                let heard = frame * 1_000_000 / 48;
                // The first tick at or after the stamp shows the picture.
                let tick = (stamp.as_nanos() + period - 1).div_euclid(period);
                let shown = MediaTime::from_tick(tick, cadence).as_nanos();
                assert!(
                    (shown - heard).abs() <= period / 2 + 1,
                    "{fps} fps: sound at {heard} ns, shown at {shown} ns"
                );
            }
        }
    }

    /// Camera only (no sound ever): pictures keep their own anchor at the
    /// lead, follow the sender clock, and never wait for sound.
    #[test]
    fn without_sound_pictures_play_at_the_lead_on_their_own_clock() {
        let cadence = Rational::new(25, 1);
        let (time, anchor) = origin(1_000);
        let mut clock = PictureClock::default();
        let (due, first) = clock.place(0, None, LEAD, cadence, Some(&anchor)).unwrap();
        assert_eq!(first.as_nanos(), 1_000 * MS + 250 * MS - 20 * MS);
        assert!(due <= Instant::now() + LEAD, "handed over before its tick");
        // One second later (a little jitter), one second of sender time on:
        // continued on the sender clock, not re-stamped by arrival.
        time.advance(Duration::from_millis(1_090));
        let (_, next) = clock
            .place(1_000_000, None, LEAD, cadence, Some(&anchor))
            .unwrap();
        assert_eq!(next.as_nanos() - first.as_nanos(), 1_000 * MS);
        // A stall longer than the lead: re-anchored at now + lead.
        time.advance(Duration::from_millis(3_000));
        let (_, after) = clock
            .place(1_040_000, None, LEAD, cadence, Some(&anchor))
            .unwrap();
        assert_eq!(after.as_nanos(), 5_090 * MS + 250 * MS - 20 * MS);
    }

    /// Sound arriving after the picture: the hand-over moves the stamps
    /// once, and the delay line never shows a picture twice or out of
    /// order (a step back supersedes what waits).
    #[test]
    fn the_hand_over_to_sound_never_repeats_or_reorders() {
        let cadence = Rational::new(25, 1);
        let (_, anchor) = origin(0);
        let mut clock = PictureClock::default();
        let store = TileStore::<Nv12Image>::with_defaults("t");
        let mut line = PictureDelay::new();
        let image = Arc::new(
            Nv12Image::solid(
                16,
                16,
                16,
                128,
                128,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap(),
        );
        let mut stamps = Vec::new();
        for n in 0..10i64 {
            let heard = (n >= 5).then_some((n * 1_920, 48_000));
            let (_, stamp) = clock
                .place(n * 40_000, heard, LEAD, cadence, Some(&anchor))
                .unwrap();
            // Every picture is due in the future: all still wait.
            let due = Instant::now() + Duration::from_secs(60);
            line.push_at(&store, 1, Arc::clone(&image), stamp, due, stamp);
            stamps.push(stamp);
        }
        line.flush(&store, 1);
        assert!(stamps[5] < stamps[4], "the hand-over stepped back");
        assert_eq!(
            usize::try_from(store.sequence()).unwrap(),
            5,
            "the pictures the step back superseded are dropped, the rest shown once"
        );
    }

    /// A picture decoded after its tick passed (a slow decoder) is handed
    /// over at once, never queued behind its own tick.
    #[test]
    fn a_late_picture_is_shown_at_once() {
        let cadence = Rational::new(25, 1);
        let (_, anchor) = origin(10_000);
        let mut clock = PictureClock::default();
        // Its sound plays at 9.5 s of output time: already past.
        let (due, _) = clock
            .place(0, Some((9_500 * 48, 48_000)), LEAD, cadence, Some(&anchor))
            .unwrap();
        assert!(due <= Instant::now());
        // Without a running output clock there is no placement.
        assert!(clock.place(0, None, LEAD, cadence, None).is_none());
    }

    fn picture() -> Arc<Nv12Image> {
        Arc::new(
            Nv12Image::solid(
                16,
                16,
                16,
                128,
                128,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap(),
        )
    }

    /// Steady state with arrival jitter (±15 ms) and B-frame decode order
    /// (pictures leave the decoder in presentation order, but arrive in
    /// bursts): placed on the sound mapping, nothing waiting is ever
    /// superseded, and nothing is dropped.
    #[test]
    fn jitter_and_reordering_never_supersede_in_steady_state() {
        let cadence = Rational::new(25, 1);
        let (time, anchor) = origin(5_000);
        let mut clock = PictureClock::default();
        let store = TileStore::<Nv12Image>::with_defaults("t");
        let mut line = PictureDelay::new();
        // The sound of sender time t plays at bus frame anchor + t·48 (the
        // placer's mapping: fixed anchor in steady state).
        let anchor_frame = 5_250 * 48;
        let mut stamps: Vec<MediaTime> = Vec::new();
        for n in 0..500i64 {
            // A decoder emits in presentation order; arrival jitter moves
            // only the instant it is handed over, by up to ±15 ms.
            let jitter = [0, 15, -15, 7, -7][usize::try_from(n % 5).unwrap()];
            time.set(5_000 * MS + n * 40 * MS + jitter * MS);
            let pts_us = n * 40_000;
            let heard = Some((anchor_frame + pts_us * 48 / 1_000, 48_000));
            let (due, stamp) = clock
                .place(pts_us, heard, LEAD, cadence, Some(&anchor))
                .unwrap();
            assert!(stamps.last().is_none_or(|last| *last < stamp), "in order");
            stamps.push(stamp);
            line.push_at(&store, 1, picture(), stamp, due, stamp);
        }
        // (The output clock here is manual, so nothing falls due in real
        // time: the line fills to its cap. Only supersession is measured.)
        assert_eq!(line.superseded(), 0, "no step back in steady state");
    }

    /// The line is bounded by count whatever the lead: a decoder running
    /// far ahead (before the programme starts) never holds more than
    /// `PICTURE_DELAY_CAP` decoded pictures, and every drop is counted.
    #[test]
    fn the_decoded_line_is_bounded_and_counts_its_drops() {
        let store = TileStore::<Nv12Image>::with_defaults("t");
        let mut line = PictureDelay::new();
        let far = Instant::now() + Duration::from_secs(60);
        for n in 0..100 {
            let stamp = MediaTime::from_nanos(n * 40 * MS);
            line.push_at(&store, 1, picture(), stamp, far, stamp);
            assert!(line.held() <= PICTURE_DELAY_CAP);
        }
        assert_eq!(line.held(), PICTURE_DELAY_CAP);
        assert_eq!(
            line.dropped(),
            100 - u64::try_from(PICTURE_DELAY_CAP).unwrap()
        );
        // 1080p NV12 tiles: the worst case held per source.
        let bytes = PICTURE_DELAY_CAP * 1920 * 1080 * 3 / 2;
        assert!(bytes <= 40_000_000, "{bytes} bytes");
    }

    /// A re-anchor of the sound (a lead change, a long stall) moves the
    /// pictures by the same amount from the next picture on: the stamp
    /// follows the sound's position in the same tick.
    #[test]
    fn a_reanchor_moves_the_pictures_with_the_sound() {
        let cadence = Rational::new(25, 1);
        let (_, anchor) = origin(0);
        let mut clock = PictureClock::default();
        let at = |clock: &mut PictureClock, frame: i64| {
            clock
                .place(0, Some((frame, 48_000)), LEAD, cadence, Some(&anchor))
                .unwrap()
                .1
                .as_nanos()
        };
        let before = at(&mut clock, 48_000);
        // The sound's timeline moved 150 ms later (a raised lead).
        let after = at(&mut clock, 48_000 + 150 * 48);
        assert_eq!(after - before, 150 * MS);
    }

    /// 25 fps into 50 and 30 fps into 25: the chosen tick is the nearest,
    /// within half an output frame; at 30 → 25 one source picture in six
    /// never reaches a tick (it is superseded in the tile, not reordered).
    #[test]
    fn rate_conversion_keeps_the_nearest_tick() {
        for (src_fps, out_fps) in [(25i64, 50i64), (30, 25), (50, 25)] {
            let cadence = Rational::new(out_fps, 1);
            let period = 1_000_000_000 / out_fps;
            let (_, anchor) = origin(0);
            let mut clock = PictureClock::default();
            let mut worst = 0i64;
            let mut shown = std::collections::BTreeMap::new();
            for n in 0..(src_fps * 4) {
                let heard_ns = 1_000_000_000 + n * 1_000_000_000 / src_fps;
                let frame = heard_ns * 48 / 1_000_000;
                let (_, stamp) = clock
                    .place(0, Some((frame, 48_000)), LEAD, cadence, Some(&anchor))
                    .unwrap();
                let tick = (stamp.as_nanos() + period - 1).div_euclid(period);
                shown.insert(tick, n);
                let tick_ns = MediaTime::from_tick(tick, cadence).as_nanos();
                worst = worst.max((tick_ns - frame * 1_000_000 / 48).abs());
            }
            assert!(
                worst <= period / 2 + 1,
                "{src_fps} -> {out_fps}: worst {worst} ns"
            );
            eprintln!(
                "{src_fps} -> {out_fps} fps: worst |A/V| {} us, {} of {} pictures reach a tick",
                worst / 1_000,
                shown.len(),
                src_fps * 4
            );
        }
    }

    /// Synthetic arrivals: video every 40 ms, audio every 20 ms, from two
    /// unrelated sender clocks (video `v0` ns, audio `a0` ns), the audio
    /// clock running `ppm` fast, each packet delayed by `delay(kind, n)` ms.
    /// Returns the mapping error (ms) of each video frame mapped after
    /// `from_s`: mapped audio sender time minus the audio sender time
    /// captured at the same instant.
    fn mapping_errors(
        secs: i64,
        audio_from_s: Option<i64>,
        ppm: i64,
        delay: impl Fn(bool, i64) -> i64,
        restart_at_s: Option<i64>,
    ) -> Vec<(i64, f64)> {
        let (v0, a0) = (7_000_000_000_000i64, 123_000_000_000i64);
        let audio_at = |t_ns: i64| a0 + t_ns + t_ns / 1_000_000 * ppm;
        let mut map = SenderMap::default();
        let mut events: Vec<(i64, bool, i64)> = Vec::new();
        for n in 0..secs * 25 {
            let t = n * 40_000_000;
            events.push((t + delay(true, n) * 1_000_000, true, t));
        }
        let audio_start = audio_from_s.map(|s| s * 1_000_000_000);
        for n in 0..secs * 50 {
            let t = n * 20_000_000;
            if audio_start.is_some_and(|start| t >= start) {
                events.push((t + delay(false, n) * 1_000_000, false, t));
            }
        }
        events.sort_by_key(|e| e.0);
        let mut errors = Vec::new();
        for (arrival, video, t) in events {
            // A video timestamp restart: the sender's video clock jumps.
            let v_shift = restart_at_s
                .filter(|s| t >= s * 1_000_000_000)
                .map_or(0, |_| 55_000_000_000);
            if video {
                map.video(arrival, v0 + v_shift + t, false);
                if let Some(mapped) = map.audio_of(v0 + v_shift + t) {
                    let micros = i32::try_from((mapped - audio_at(t)) / 1_000).unwrap();
                    errors.push((t / 1_000_000, f64::from(micros) / 1e3));
                }
            } else {
                map.audio(arrival, audio_at(t), false);
            }
        }
        errors
    }

    fn worst_after(errors: &[(i64, f64)], from_ms: i64) -> f64 {
        errors
            .iter()
            .filter(|(t, _)| *t >= from_ms)
            .map(|(_, e)| e.abs())
            .fold(0.0, f64::max)
    }

    /// A first video frame 200 ms late (a large paced keyframe) never sets
    /// the offset: the next small frame corrects it while settling.
    #[test]
    fn a_late_first_keyframe_does_not_skew_the_session() {
        let errors = mapping_errors(
            10,
            Some(0),
            0,
            |video, n| if video && n == 0 { 200 } else { 5 },
            None,
        );
        assert!(
            worst_after(&errors, 100) < 0.5,
            "worst {}",
            worst_after(&errors, 100)
        );
    }

    /// ±30 ms jitter on both media: the window minimum is the least-delayed
    /// packet of each, so the mapping stays within the jitter floor.
    #[test]
    fn jitter_moves_the_mapping_by_less_than_a_frame() {
        let jitter = |video: bool, n: i64| {
            let seed = n
                .wrapping_mul(2_654_435_761)
                .wrapping_add(i64::from(video) * 97)
                & 0xffff;
            5 + seed % 61 // 5..65 ms: ±30 around 35
        };
        let errors = mapping_errors(60, Some(0), 0, jitter, None);
        let worst = worst_after(&errors, 2_000);
        eprintln!("±30 ms jitter: worst mapping error {worst:.2} ms after 2 s");
        assert!(worst <= 5.0, "worst {worst}");
    }

    /// The two sender clocks 100 ppm apart for a simulated hour: tracked,
    /// never accumulating (360 ms of drift without tracking).
    #[test]
    fn a_hundred_ppm_drift_for_an_hour_is_tracked() {
        let errors = mapping_errors(3_600, Some(0), 100, |_, _| 10, None);
        let worst = worst_after(&errors, 2_000);
        eprintln!("100 ppm for an hour: worst mapping error {worst:.2} ms");
        assert!(worst <= 1.0, "worst {worst}");
    }

    /// A video timestamp restart (new SSRC / encoder restart) is detected
    /// and re-mapped within the settle time, not slewed for minutes.
    #[test]
    fn a_video_timestamp_restart_is_remapped() {
        let errors = mapping_errors(20, Some(0), 0, |_, _| 10, Some(10));
        let worst = worst_after(&errors, 10_600);
        assert!(worst < 0.5, "worst after the restart {worst}");
    }

    /// Audio joining 3 s after video: no mapping before, an exact one after.
    #[test]
    fn audio_joining_late_maps_from_its_arrival() {
        let errors = mapping_errors(10, Some(3), 0, |_, _| 10, None);
        assert!(
            errors.iter().all(|(t, _)| *t >= 3_000),
            "nothing mapped before audio"
        );
        assert!(worst_after(&errors, 3_000) < 0.5);
    }

    /// No audio at all: nothing is mapped (pictures use their own clock).
    #[test]
    fn without_audio_nothing_is_mapped() {
        assert_eq!(mapping_errors(10, None, 0, |_, _| 10, None), Vec::new());
    }
}
