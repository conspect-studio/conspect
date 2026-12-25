//! The program-bus mix on the output clock (AUD-3, [`ProgramBus`]).
//!
//! [`ProgramBus`] composes the three audio primitives into the one operation the
//! output clock needs each tick:
//!
//! * [`SampleClock`](crate::cadence::SampleClock) — how many samples this tick
//!   owes (exact, drift-free; the audio side of invariant #1/#3);
//! * one [`AudioStore`](crate::store::AudioStore) per routed source — the
//!   last-good, silence-filling, lock-free read (a stalled source is silence,
//!   never a gap);
//! * the [`Mixer`](crate::mixer::Mixer) — sum the routed inputs at their program
//!   gains into the program bus.
//!
//! Each [`ProgramBus::tick`] pulls exactly `samples_per_tick` frames from every
//! source and returns the mixed program [`AudioBlock`] of exactly that length.
//! It does **no I/O and cannot block** — the stores are wait-free reads — so it
//! is safe to call on the output-clock hot loop (invariant #1), and it never
//! back-pressures any input (invariant #10). The encode + dual-stream mux of the
//! returned block is AUD-4.

use std::sync::Arc;

use multiview_core::time::Rational;

use crate::cadence::SampleClock;
use crate::format::{AudioBlock, AudioFormat};
use crate::mixer::{GainRamp, Mixer, RoutePoint};
use crate::store::AudioStore;

/// The live-apply class of an audio switch (invariant #11): whether it is a
/// hot/seamless frame-boundary change (Class-1) or a controlled-reset change
/// that pays a transcode/migration (Class-2).
///
/// This mirrors the engine-wide Class-1/Class-2 split; it is restated here as a
/// small, dependency-free enum so the audio crate (which sits below the engine
/// and control crates) can surface the class of a [`SwitchTier`] without a
/// crate-dependency cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ApplyClass {
    /// Hot / seamless at a frame boundary — no encoder/session reset.
    Class1,
    /// Controlled reset: a decode → mix → re-encode (or make-before-break)
    /// transition the operator opts into.
    Class2,
}

/// Which pop-avoidance tier an audio switch uses (RT-9, decoupled-routing §5
/// "Two tiers, surfaced as a badge").
///
/// The two tiers reflect a real DSP floor:
///
/// * [`SoftStep`](Self::SoftStep) — a **coded passthrough** switch: an
///   AU-aligned step in the coded domain. It is video-clean and hot (Class-1),
///   but the AAC IMDCT/TDAC overlap-add seam transient is *uncancellable* in the
///   coded domain, so it is **not guaranteed pop-free**. This crate models the
///   tier (so a caller/UI can badge it) but does not implement the coded path.
/// * [`ClickFree`](Self::ClickFree) — a **decode → program-bus cross-fade →
///   re-encode** switch: the equal-power [`GainRamp`] cross-fade implemented here
///   ([`ProgramBus::repoint_crossfade`]). It is genuinely pop-free but pays the
///   transcode floor, so it is **Class-2** (the operator opts in).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SwitchTier {
    /// Coded passthrough, AU-aligned step. Class-1, video-clean, not guaranteed
    /// pop-free.
    SoftStep,
    /// Decoded-bus equal-power cross-fade. Class-2, genuinely pop-free.
    ClickFree,
}

impl SwitchTier {
    /// The invariant-#11 apply class of this tier: [`SoftStep`](Self::SoftStep)
    /// is [`Class1`](ApplyClass::Class1); [`ClickFree`](Self::ClickFree) is
    /// [`Class2`](ApplyClass::Class2).
    #[must_use]
    pub const fn class(self) -> ApplyClass {
        match self {
            Self::SoftStep => ApplyClass::Class1,
            Self::ClickFree => ApplyClass::Class2,
        }
    }

    /// Whether this tier is *guaranteed* pop-free. Only the decoded-bus
    /// [`ClickFree`](Self::ClickFree) cross-fade is; the coded
    /// [`SoftStep`](Self::SoftStep) leaves an uncancellable seam transient.
    #[must_use]
    pub const fn is_pop_free(self) -> bool {
        matches!(self, Self::ClickFree)
    }
}

/// The program-bus mixer driven by the output clock.
///
/// Build one per run at the canonical program format with [`ProgramBus::new`],
/// register each source with [`ProgramBus::add_source`], then call
/// [`ProgramBus::tick`] once per output tick.
#[derive(Debug)]
pub struct ProgramBus {
    mixer: Mixer,
    clock: SampleClock,
    /// The output cadence the bus is paced by.
    cadence: Rational,
    /// Per routed source: its mixer route point + the store the output clock
    /// pulls from. Shared (`Arc`) with the source's decode thread, which
    /// publishes into the same store.
    routes: Vec<(RoutePoint, Arc<AudioStore>)>,
    /// Outgoing strips that are fading out during a cross-fade (RT-9). Each is a
    /// temporary route reading the *old* store at a declining (`cos`) ramp; once
    /// its ramp completes it is reclaimed from the mixer and dropped from
    /// `routes`. Tracked here, with the channel it fades out of, so
    /// [`mix`](ProgramBus::mix) can retire it on the tick the ramp finishes.
    fading_out: Vec<(RoutePoint, RoutePoint)>,
    format: AudioFormat,
    /// Mix-minus returns (#1070): each is the program minus a set of input ids,
    /// summed in the same pass as the program. Empty unless a return is
    /// registered, so a bus without returns does no extra work.
    returns: Vec<ReturnBus>,
}

/// The most mix-minus returns one bus computes (each one is a full extra sum
/// per mix; see `docs/architecture/mix-minus-returns.md`).
pub const MAX_RETURN_BUSES: usize = 8;

/// One mix-minus return: the excluded input ids and the interleaved samples
/// mixed since the consumer last took them.
#[derive(Debug)]
struct ReturnBus {
    exclude: Vec<String>,
    pending: Vec<f32>,
}

impl ProgramBus {
    /// Build an empty program bus at `format`, paced by output cadence `fps`.
    #[must_use]
    pub fn new(format: AudioFormat, fps: Rational) -> Self {
        Self {
            mixer: Mixer::new(format),
            clock: SampleClock::new(format.sample_rate(), fps),
            cadence: fps,
            routes: Vec::new(),
            fading_out: Vec::new(),
            format,
            returns: Vec::new(),
        }
    }

    /// Register a mix-minus return: from now on every mix also sums the program
    /// **without** the strips whose input id is in `exclude`, from the very same
    /// blocks, gains, ramps and cross-fades (so mute, live gain, member
    /// join/leave and hot-swap act on the return on the same sample). Returns
    /// the return's index, or `None` when [`MAX_RETURN_BUSES`] are registered.
    /// An identical exclusion set (order-insensitive) reuses its index.
    pub fn add_return(&mut self, exclude: &[String]) -> Option<usize> {
        let mut exclude = exclude.to_vec();
        exclude.sort();
        exclude.dedup();
        if let Some(index) = self.returns.iter().position(|r| r.exclude == exclude) {
            return Some(index);
        }
        if self.returns.len() >= MAX_RETURN_BUSES {
            return None;
        }
        self.returns.push(ReturnBus {
            exclude,
            pending: Vec::new(),
        });
        Some(self.returns.len() - 1)
    }

    /// The number of registered mix-minus returns.
    #[must_use]
    pub fn return_count(&self) -> usize {
        self.returns.len()
    }

    /// The strips mix-minus return `index` leaves out (sorted), as registered.
    #[must_use]
    pub fn return_exclusion(&self, index: usize) -> Option<&[String]> {
        self.returns.get(index).map(|r| r.exclude.as_slice())
    }

    /// Take every return's samples mixed since the last take, each fitted to
    /// exactly `frames` frames: the latest `frames` are kept, and a shortfall is
    /// silence at the front. The consumer passes the frame count of the program
    /// block it just took, so each return stays sample-locked to the program on
    /// the same output tick. Nothing is retained past one second of audio
    /// between takes (bounded; drop oldest).
    pub fn take_returns(&mut self, frames: usize) -> Vec<AudioBlock> {
        let channels = self.format.channel_count();
        let want = frames.saturating_mul(channels);
        self.returns
            .iter_mut()
            .map(|r| {
                let pending = std::mem::take(&mut r.pending);
                let mut samples = Vec::with_capacity(want);
                samples.resize(want.saturating_sub(pending.len()), 0.0);
                let skip = pending.len().saturating_sub(want);
                samples.extend_from_slice(pending.get(skip..).unwrap_or_default());
                AudioBlock::from_interleaved(self.format, samples)
                    .unwrap_or_else(|_| AudioBlock::silence(self.format, frames))
            })
            .collect()
    }

    /// Route a source's audio store onto the program bus at linear `program_gain`,
    /// returning the [`RoutePoint`] that now reads it.
    ///
    /// The store must already be at the bus [`format`](Self::format) (every
    /// source decode resamples to the canonical program format upstream).
    ///
    /// This **appends** a new route; to swap which store an *existing* route
    /// point reads (an audio breakaway / re-point), use
    /// [`repoint`](Self::repoint).
    pub fn add_source(
        &mut self,
        id: impl Into<String>,
        store: Arc<AudioStore>,
        program_gain: f64,
    ) -> RoutePoint {
        let point = self.mixer.add_input(id);
        self.mixer.route_to_program(point, program_gain);
        self.routes.push((point, store));
        point
    }

    /// Take a route off the bus (a live source removal): its mixer strip is
    /// reclaimed (slot reused — invariant #9) and its store is never read
    /// again. Returns `false` for an unknown/stale point. No I/O, cannot block.
    pub fn remove_source(&mut self, point: RoutePoint) -> bool {
        if !self.routes.iter().any(|(p, _)| *p == point) {
            return false;
        }
        self.routes.retain(|(p, _)| *p != point);
        self.mixer.remove_input(point)
    }

    /// Re-point an **existing** route point onto a different `Arc<AudioStore>`
    /// (replace semantics) — the audio-breakaway primitive (RT-8a).
    ///
    /// Distinct from [`add_source`](Self::add_source)'s append: this swaps the
    /// store bound to a route point already on the bus, leaving its mixer strip
    /// (gain/route/id) untouched, so the program bus channel now reads the new
    /// source. To keep the switch **sample-aligned at the seam** (no silence gap,
    /// no climb from frame 0 through a warm store's evicted history), the new
    /// store's read cursor is seeked to its live edge
    /// ([`AudioStore::seek_to_live_edge`]) as part of the re-point — unless the
    /// bus is already playing it, when it continues from where it is (#772).
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::UnknownInput`](crate::error::AudioError::UnknownInput)
    /// if `point` is not a route on this bus — an honest error, never a panic and
    /// never a silent wrong-source bind.
    pub fn repoint(
        &mut self,
        point: RoutePoint,
        store: Arc<AudioStore>,
    ) -> crate::error::Result<()> {
        let on_bus = self.plays(&store);
        let slot = self
            .routes
            .iter_mut()
            .find(|(p, _)| *p == point)
            .map(|(_, s)| s)
            .ok_or(crate::error::AudioError::UnknownInput(point.index()))?;
        // Align the warm store to its live edge so the seam reads fresh audio,
        // not silence climbing from frame 0 through evicted history.
        if !on_bus {
            store.seek_to_live_edge();
        }
        *slot = store;
        Ok(())
    }

    /// Whether any strip reads `store`. Its one cursor is then in use, and
    /// moving it would make that strip skip.
    fn plays(&self, store: &Arc<AudioStore>) -> bool {
        self.routes.iter().any(|(_, s)| Arc::ptr_eq(s, store))
    }

    /// Re-point an existing route point onto a new store with an **equal-power
    /// cross-fade** instead of a hard swap — the pop-avoidance breakaway (RT-9,
    /// the CLICK-FREE tier of decoupled-routing §5).
    ///
    /// A plain [`repoint`](Self::repoint) is sample-accurate but
    /// waveform-discontinuous at the seam, so it **clicks**. This instead fades
    /// over `ramp_frames` (~10 ms worth, e.g. 480 frames @ 48 kHz):
    ///
    /// * the OLD store stays routed on a temporary "outgoing" strip at a
    ///   declining `cos` taper ([`GainRamp::down`]);
    /// * the channel `point` is re-pointed to the NEW store (seeked to its live
    ///   edge, exactly like [`repoint`]) and given a rising `sin` taper
    ///   ([`GainRamp::up`]);
    /// * because `sin² + cos² = 1`, the summed power is **constant** across the
    ///   fade (no audible dip), and the per-sample envelope (applied inside
    ///   [`Mixer::mix_program`]) means **no sample discontinuity** at the seam (no
    ///   click) even when the fade spans a tick block;
    /// * when the down-ramp completes the outgoing strip is **reclaimed**
    ///   ([`Mixer::remove_input`]) so the old source no longer contributes (no
    ///   lingering double-count) and its mixer slot is returned for reuse (the
    ///   strip storage stays bounded across cross-fades — invariant #9).
    ///
    /// Two cases do not add a second copy of audio the channel already plays,
    /// which would add up to more than its level (#772). Taking the store the
    /// channel is on changes nothing. Taking back the store it is still fading
    /// out fades that one up again from the gain it had reached.
    ///
    /// Returns the [`SwitchTier`] applied: [`SwitchTier::ClickFree`] for a real
    /// cross-fade (`ramp_frames > 0`), or [`SwitchTier::SoftStep`] when
    /// `ramp_frames == 0` (a degenerate request degrades to the hard
    /// [`repoint`](Self::repoint) swap rather than a zero-length fade).
    ///
    /// Does no I/O and cannot block (it only mutates the route table and seeks a
    /// cursor), so it is safe on the frame-boundary control hook (invariants
    /// #1/#10).
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::UnknownInput`](crate::error::AudioError::UnknownInput)
    /// if `point` is not a route on this bus — never a panic, never a silent
    /// wrong-source bind.
    pub fn repoint_crossfade(
        &mut self,
        point: RoutePoint,
        store: Arc<AudioStore>,
        ramp_frames: usize,
    ) -> crate::error::Result<SwitchTier> {
        // A zero-length ramp is a hard step (the SOFT-STEP-equivalent fast cut).
        if ramp_frames == 0 {
            self.repoint(point, store)?;
            return Ok(SwitchTier::SoftStep);
        }

        // Locate the channel and capture the OLD store before we overwrite it.
        let old_store = self
            .routes
            .iter()
            .find(|(p, _)| *p == point)
            .map(|(_, s)| Arc::clone(s))
            .ok_or(crate::error::AudioError::UnknownInput(point.index()))?;
        if Arc::ptr_eq(&old_store, &store) {
            return Ok(SwitchTier::ClickFree);
        }
        // The gain the channel is at now, and the one it settles at: they
        // differ while a fade is running.
        let current = self.current_gain(point);
        let settled = self.program_gain(point).unwrap_or(1.0);
        let on_bus = self.plays(&store);
        // The store coming back, if this channel is still fading it out.
        let returning = self.fading_out.iter().position(|&(out, of)| {
            of == point
                && self
                    .routes
                    .iter()
                    .any(|(p, s)| *p == out && Arc::ptr_eq(s, &store))
        });
        let from = returning.map_or(0.0, |index| {
            let (out, _) = self.fading_out.remove(index);
            let gain = self.current_gain(out);
            self.mixer.remove_input(out);
            self.routes.retain(|(p, _)| *p != out);
            gain
        });

        // OUTGOING strip: a fresh route reading the OLD store, faded out on a
        // `cos` taper from the channel's current gain to silence. Its cursor is
        // continued from where the channel left off (it is the same store the
        // channel was just reading), so the fade-out audio is continuous.
        let out_id = self
            .mixer
            .input_id(point)
            .map_or_else(|| "xfade-out".to_owned(), str::to_owned);
        let out_point = self.mixer.add_input(out_id);
        self.ramp_gain(out_point, current, 0.0, ramp_frames);
        self.routes.push((out_point, old_store));
        self.fading_out.push((out_point, point));

        // INCOMING: re-point the channel onto the NEW store (live-edge seek, as
        // in `repoint`) and fade it in on a `sin` taper. The channel keeps its
        // identity (`point`), so subsequent re-points still address it.
        if !on_bus {
            store.seek_to_live_edge();
        }
        if let Some(slot) = self
            .routes
            .iter_mut()
            .find(|(p, _)| *p == point)
            .map(|(_, s)| s)
        {
            *slot = store;
        }
        self.ramp_gain(point, from, settled, ramp_frames);

        Ok(SwitchTier::ClickFree)
    }

    /// Move a route's steady program gain to `gain` (linear) over `ramp_frames`
    /// with a per-sample envelope — the click-free live re-gain (include/exclude,
    /// `gain_db`, `mute` are all gain changes: every input rides the bus, an
    /// unrouted one at zero gain).
    ///
    /// The ramp starts from the route's **current effective** gain (including any
    /// in-flight ramp's position), so a re-gain issued mid-fade is continuous. The
    /// mixer's envelope is bounded to `[0, 1]`, so the strip's base is set to the
    /// larger endpoint and the envelope runs between the two ratios; on
    /// completion the steady gain settles at exactly `gain`. `ramp_frames == 0`
    /// (or an unchanged gain) is an immediate set. Does no I/O and cannot block.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::UnknownInput`](crate::error::AudioError::UnknownInput)
    /// if `point` is not a live route on this bus.
    pub fn set_program_gain_ramped(
        &mut self,
        point: RoutePoint,
        gain: f64,
        ramp_frames: usize,
    ) -> crate::error::Result<()> {
        if !self.routes.iter().any(|(p, _)| *p == point) {
            return Err(crate::error::AudioError::UnknownInput(point.index()));
        }
        let target = if gain.is_finite() { gain.max(0.0) } else { 0.0 };
        let current = self.current_gain(point);
        self.ramp_gain(point, current, target, ramp_frames);
        Ok(())
    }

    /// The gain of a strip right now, part-way through any fade.
    fn current_gain(&self, point: RoutePoint) -> f64 {
        let base = self.mixer.program_gain(point).unwrap_or(0.0);
        match self.mixer.gain_ramp(point) {
            Some(ramp) => base * f64::from(ramp.envelope_at(ramp.frames_done)),
            None => base,
        }
    }

    /// Fade a strip from gain `current` to `target` over `ramp_frames`, or set
    /// `target` at once when there is nothing to fade.
    fn ramp_gain(&mut self, point: RoutePoint, current: f64, target: f64, ramp_frames: usize) {
        let hi = current.max(target);
        if ramp_frames == 0 || hi <= 0.0 || (current - target).abs() < 1e-9 {
            self.mixer.clear_gain_ramp(point);
            self.mixer.route_to_program(point, target);
            return;
        }
        self.mixer.route_to_program(point, hi);
        self.mixer.set_gain_ramp(
            point,
            GainRamp {
                from: current / hi,
                to: target / hi,
                frames_total: ramp_frames,
                frames_done: 0,
            },
        );
    }

    /// The in-flight program-gain ramp of a route, if one is running.
    #[must_use]
    pub fn program_gain_ramp(&self, point: RoutePoint) -> Option<crate::mixer::GainRamp> {
        self.mixer.gain_ramp(point)
    }

    /// The steady program gain of a route (the endpoint any in-flight ramp
    /// settles at is applied on completion), or `None` for an unknown route.
    #[must_use]
    pub fn program_gain(&self, point: RoutePoint) -> Option<f64> {
        let base = self.mixer.program_gain(point)?;
        Some(match self.mixer.gain_ramp(point) {
            Some(ramp) => base * f64::from(ramp.envelope_at(ramp.frames_total)),
            None => base,
        })
    }

    /// The program-bus format.
    #[must_use]
    pub const fn format(&self) -> AudioFormat {
        self.format
    }

    /// The number of physical mixer input-strip slots backing this bus
    /// (occupied strips + any reclaimed-free slots).
    ///
    /// The bounded-memory observable for the cross-fade path (invariant #9):
    /// repeated completed cross-fades must **reuse** their retired strip slots,
    /// so this stays bounded and never grows one leaked strip per fade. See
    /// [`Mixer::slot_count`](crate::mixer::Mixer::slot_count).
    #[must_use]
    pub fn mixer_slot_count(&self) -> usize {
        self.mixer.slot_count()
    }

    /// The number of currently-occupied mixer strips on this bus: the routed
    /// channel(s) plus any in-flight cross-fade's outgoing strip. A completed
    /// fade's outgoing strip is reclaimed and is **not** counted. See
    /// [`Mixer::live_input_count`](crate::mixer::Mixer::live_input_count).
    #[must_use]
    pub fn live_strip_count(&self) -> usize {
        self.mixer.live_input_count()
    }

    /// The discrete (pre-mix, unaltered) block each routed source contributed to
    /// the **last** mix, as `(source id, block)`, in route order. Read-only; the
    /// per-input meter tap (AUD-8 / SW-14) reads this after each tick. Empty
    /// before the first mix.
    #[must_use]
    pub fn input_tracks(&self) -> Vec<(&str, &AudioBlock)> {
        self.routes
            .iter()
            .filter_map(|(point, _)| {
                let id = self.mixer.input_id(*point)?;
                let block = self.mixer.discrete_track(*point)?;
                Some((id, block))
            })
            .collect()
    }

    /// Mix one output tick of program audio.
    ///
    /// Advances the [`SampleClock`] by one tick to
    /// get this tick's exact sample budget, then mixes (see [`tick_to`](Self::tick_to)
    /// for the per-source pull). Use this when the consumer is guaranteed to call
    /// exactly once per output tick; under `DropOnOverload` (where some ticks are
    /// skipped) drive the bus by the absolute tick index with
    /// [`tick_to`](Self::tick_to) instead, so audio cannot drift from video
    /// (invariant #3).
    pub fn tick(&mut self) -> AudioBlock {
        let start = self.clock_frame();
        let frames = self.clock.next_tick();
        self.mix(start, frames)
    }

    /// The output-timeline frame of output tick `tick` (`total_at(tick)`): where
    /// the bus reads timeline stores for that tick.
    #[must_use]
    pub fn position_at(&self, tick: u64) -> i64 {
        i64::try_from(self.clock.total_at(tick)).unwrap_or(i64::MAX)
    }

    /// The output cadence this bus is paced by.
    #[must_use]
    pub const fn cadence(&self) -> Rational {
        self.cadence
    }

    /// The ids of the routed sources whose store is a timeline store (locked to
    /// vision).
    #[must_use]
    pub fn timeline_source_ids(&self) -> Vec<String> {
        self.timeline_sources().map(str::to_owned).collect()
    }

    /// Borrow current timeline membership in route order, including changes
    /// that preserve strip count. Does not allocate or advance the mix.
    pub fn timeline_sources(&self) -> impl Iterator<Item = &str> {
        self.routes
            .iter()
            .filter(|(_, store)| store.is_timeline())
            .filter_map(|(point, _)| self.mixer.input_id(*point))
    }

    /// The bus's absolute sample position: the output-timeline frame the next
    /// mixed sample belongs to (`total_at(ticks)`).
    fn clock_frame(&self) -> i64 {
        i64::try_from(self.clock.total_at(self.clock.tick_count())).unwrap_or(i64::MAX)
    }

    /// Mix program audio up to the absolute output **tick index** `target_tick`.
    ///
    /// Advances the [`SampleClock`] to `target_tick`,
    /// **catching up the samples for any ticks that were skipped** since the last
    /// call (e.g. a `DropOnOverload` gap), and returns an [`AudioBlock`] of
    /// exactly that many frames. Because the sample budget is a pure function of
    /// the tick index — not paced by surviving frames — the cumulative emitted
    /// samples stay locked to `SampleClock::total_at(target_tick)`, so audio
    /// never drifts away from the video tick timeline (invariant #3, RT-8a). A
    /// `target_tick` at or behind the clock is a no-op (returns a zero-length
    /// block; the clock never rewinds).
    ///
    /// This is the API RT-8b drives from the output tick index carried on each
    /// `StreamItem`; combined with [`repoint`](Self::repoint)'s live-edge seek it
    /// keeps an audio breakaway lip-synced across overload gaps.
    pub fn tick_to(&mut self, target_tick: u64) -> AudioBlock {
        let start = self.clock_frame();
        let frames = self.clock.advance_to(target_tick);
        self.mix(start, frames)
    }

    /// Pull `frames` from each routed source's store and mix the program bus,
    /// returning an [`AudioBlock`] of exactly `frames` frames — never shorter,
    /// never absent (the audio continuity guarantee). Does no I/O and cannot
    /// block (the stores are wait-free reads), so it is safe on the output-clock
    /// hot loop (invariant #1) and never back-pressures any input (invariant #10).
    ///
    /// A [`timeline`](AudioStore::is_timeline) store (audio placed at output-time
    /// frames, locked to vision) is read at `start` — the bus clock's own
    /// absolute frame — so it can never drift from, or re-sync away from, the
    /// output timeline.
    ///
    /// A store on several strips is read once and every strip gets that block:
    /// each read advances its one cursor, so reading it per strip would make
    /// all of them skip (#772).
    fn mix(&mut self, start: i64, frames: usize) -> AudioBlock {
        // Pull-and-submit + mix with the PRE-advance envelope position (so this
        // tick's block uses the ramp values for its own frames), then advance the
        // ramps and retire any completed cross-fade. Disjoint field borrows:
        // `routes` (read) + `mixer` (mutated) are different fields.
        let block = {
            let Self {
                mixer,
                routes,
                format,
                returns,
                ..
            } = self;
            for (index, (point, store)) in routes.iter().enumerate() {
                let earlier = routes
                    .iter()
                    .take(index)
                    .find(|(_, s)| Arc::ptr_eq(s, store))
                    .and_then(|(p, _)| mixer.discrete_track(*p).cloned());
                if let Some(block) = earlier {
                    let _ = mixer.submit(*point, block);
                    continue;
                }
                // `read` always returns exactly `frames` frames at the store
                // format (= the bus format), so `submit` cannot fail on a format
                // mismatch; a (impossible) error degrades to dropping that input
                // this tick rather than panicking on the hot loop.
                if store.is_timeline() || store.is_line_up_tone() {
                    store.seek_to(start);
                }
                let block = store.read(frames);
                let _ = mixer.submit(*point, block);
            }
            // The mix is `frames` long whenever any source submitted (each
            // submits exactly `frames`); with no sources it is empty — fall back
            // to a full budget of silence so the program bus is never short or
            // absent.
            let program = match mixer.mix_program() {
                Some(block) if block.frame_count() == frames => block,
                _ => AudioBlock::silence(*format, frames),
            };
            // Mix-minus returns: the same submitted blocks and envelopes (read
            // before the ramps advance below), minus the excluded strips. A set
            // that excludes no routed strip is the program itself.
            let cap = usize::try_from(format.sample_rate())
                .unwrap_or(usize::MAX)
                .max(frames)
                .saturating_mul(format.channel_count());
            for ret in returns.iter_mut() {
                if mixer.routes_any(&ret.exclude) {
                    // Every routed strip submitted `frames`, so the mix is
                    // `frames` long; anything else degrades to silence.
                    let len = ret.pending.len();
                    if let Some(block) = mixer
                        .mix_program_excluding(&ret.exclude)
                        .filter(|block| block.frame_count() == frames)
                    {
                        ret.pending.extend_from_slice(block.interleaved());
                    } else {
                        ret.pending.resize(len + program.interleaved().len(), 0.0);
                    }
                } else {
                    ret.pending.extend_from_slice(program.interleaved());
                }
                if ret.pending.len() > cap {
                    let drop = ret.pending.len() - cap;
                    ret.pending.drain(..drop);
                }
            }
            program
        };

        // Advance every in-flight ramp by this tick's budget, then retire any
        // outgoing cross-fade strip whose `cos` taper has run out: reclaim its
        // mixer slot so the old source contributes nothing more (no lingering
        // double-count) and the slot is reused rather than leaked (invariant #9),
        // and drop it from the route table (its cursor freezes; never read again).
        self.mixer.advance_ramps(frames);
        self.retire_completed_fades();

        block
    }

    /// Reclaim any outgoing cross-fade strip whose ramp has completed. A retired
    /// ramp is gone from the mixer (`advance_ramps` cleared it), so a `fading_out`
    /// strip with no ramp left has finished its fade-out.
    ///
    /// A finished strip is **removed** from the mixer
    /// ([`Mixer::remove_input`](crate::mixer::Mixer::remove_input)) — not merely
    /// unrouted — so its slot is returned to the mixer's free-list for reuse and
    /// the strip storage stays bounded across arbitrarily many cross-fades
    /// (invariant #9), and it is dropped from the bus read loop (its cursor
    /// freezes; the old source is never read again).
    fn retire_completed_fades(&mut self) {
        let Self {
            mixer,
            routes,
            fading_out,
            ..
        } = self;
        fading_out.retain(|&(out_point, _)| {
            if mixer.gain_ramp(out_point).is_some() {
                return true; // still fading
            }
            // Fade done: reclaim the strip's mixer slot (returned to the free-list
            // for reuse) and take it out of the bus read loop.
            mixer.remove_input(out_point);
            routes.retain(|(p, _)| *p != out_point);
            false
        });
    }
}
