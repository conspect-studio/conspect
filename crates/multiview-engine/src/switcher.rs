//! Pure, frame-boundary M/E switcher value machine (ADR-0054/0055).
//!
//! The caller drains intents at the tick boundary, passes the *same* output
//! [`Tick`] used for composition, and applies the returned projection. No time
//! source, I/O, shared lock or asynchronous work is involved here.
use std::sync::Arc;

use multiview_core::switcher::{
    ArmedSet, FrameCount, Progress, SourceRef, StingerTiming, TransitionDescriptor,
};
use thiserror::Error;

/// Upstream keys per M/E (ADR-0113 §7 hard limit). The machine stores its
/// key states in a fixed array, so staging it for a rejected frame (a clone
/// on every tick of a flight) never allocates.
pub const MAX_KEYS: usize = 4;

use crate::clock::Tick;

/// Invalid M/E configuration or take request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum SwitcherError {
    /// There is no element selected for the next transition.
    #[error("at least one background or key element must be armed")]
    NothingArmed,
    /// An armed key does not exist on this M/E or is selected twice.
    #[error("armed keys must be distinct and within the M/E's 1-based key indices")]
    InvalidKey,
    /// The descriptor has an invalid timing or switch point.
    #[error("invalid transition descriptor")]
    InvalidTransition,
    /// Configuration cannot change during an active take.
    #[error("cannot change switcher configuration during an active take")]
    InFlight,
}

/// One immutable frame-boundary projection for the render-plan resolver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitcherProjection {
    /// Exact progress, including the terminal `1` projection on completion.
    pub progress: Progress,
    /// Whether this command started a previously idle transition.
    pub started: bool,
    /// True exactly once per completed take, regardless of verb.
    pub completed: bool,
}

impl SwitcherProjection {
    fn idle() -> Self {
        Self {
            progress: Progress::ZERO,
            started: false,
            completed: false,
        }
    }
}

#[derive(Debug, Clone)]
enum Flight {
    Auto {
        start: i128,
        rate: FrameCount,
        min_progress: Option<Progress>,
        /// A stinger's take already swapped the buses; the flight is in its
        /// clip tail (ADR-0112 §5). Always `false` for every other kind.
        swapped: bool,
    },
    Manual {
        position: u16,
    },
}

/// Owns the program/preview scenes, USK on-air state and next-transition setup.
///
/// Instances are per M/E; `flip_flop` defaults to true independently for each.
/// All commands mutate only this value and return a projection to apply at the
/// calling frame boundary. In-flight descriptors and arming are frozen by
/// rejecting configuration changes until completion or abort.
#[derive(Debug, Clone)]
pub struct SwitcherState {
    program: SourceRef,
    preview: SourceRef,
    /// Key on-air states, the first `key_count` entries in use.
    keys_on_air: [bool; MAX_KEYS],
    key_count: usize,
    /// Shared so the per-tick staging clone is a refcount increment (an
    /// `ArmedSet` holds a `Vec`); replaced only by [`Self::arm`].
    armed: Arc<ArmedSet>,
    /// The operator's selection (ADR-0112 §4): never changed by an AUTO.
    transition: TransitionDescriptor,
    /// The descriptor an AUTO started with [`Self::auto_with`] renders: the
    /// selection with the AUTO's own rate. `None` when the flight (or the
    /// idle machine) follows the selection itself.
    flight_transition: Option<TransitionDescriptor>,
    flip_flop: bool,
    flight: Option<Flight>,
    completion_count: u64,
    // ADR-0055 Decisions 5–6 / ADR-T015 §3: an ended take cannot reuse a
    // nonzero physical lever reading; only a bottom sample re-arms the lever.
    last_manual_position: u16,
    lever_out_of_sync: bool,
}

impl SwitcherState {
    /// Read the current durable bus selections.
    #[must_use]
    pub fn buses(&self) -> (&SourceRef, &SourceRef) {
        (&self.program, &self.preview)
    }

    /// Build one M/E with a background take armed and flip-flop enabled.
    /// `keys_on_air` gives the number of upstream keys and their starting
    /// states; at most [`MAX_KEYS`] are kept (the config refuses more).
    #[must_use]
    pub fn new(program: SourceRef, preview: SourceRef, keys_on_air: Vec<bool>) -> Self {
        let mut keys = [false; MAX_KEYS];
        let key_count = keys_on_air.len().min(MAX_KEYS);
        for (slot, on) in keys.iter_mut().zip(keys_on_air) {
            *slot = on;
        }
        Self {
            program,
            preview,
            keys_on_air: keys,
            key_count,
            armed: Arc::new(ArmedSet::default().with_background()),
            transition: TransitionDescriptor::Cut,
            flight_transition: None,
            flip_flop: true,
            flight: None,
            completion_count: 0,
            last_manual_position: 0,
            lever_out_of_sync: false,
        }
    }

    /// Current program background scene.
    #[must_use]
    pub fn program(&self) -> &SourceRef {
        &self.program
    }
    /// Current preview background scene.
    #[must_use]
    pub fn preview(&self) -> &SourceRef {
        &self.preview
    }
    /// Key on-air states in one-based key order.
    #[must_use]
    pub fn keys_on_air(&self) -> &[bool] {
        self.keys_on_air.get(..self.key_count).unwrap_or(&[])
    }
    /// The selected next-transition elements.
    #[must_use]
    pub fn armed(&self) -> &ArmedSet {
        &self.armed
    }
    /// The shared arm set (an `Arc` clone restores it without allocating).
    #[must_use]
    pub fn armed_shared(&self) -> &Arc<ArmedSet> {
        &self.armed
    }
    /// Put back an arm set captured by [`Self::armed_shared`] (a rejected
    /// tick's rollback; no validation: it was valid when captured).
    pub fn restore_armed(&mut self, armed: Arc<ArmedSet>) {
        self.armed = armed;
    }
    /// The selected transition descriptor: the operator's selection, which
    /// an AUTO's own rate never replaces (ADR-0112 §4).
    #[must_use]
    pub fn transition(&self) -> &TransitionDescriptor {
        &self.transition
    }
    /// The descriptor the active take renders: the AUTO's flight descriptor
    /// (see [`Self::auto_with`]) while one is in flight, else the selection.
    #[must_use]
    pub fn active_transition(&self) -> &TransitionDescriptor {
        self.flight_transition.as_ref().unwrap_or(&self.transition)
    }
    /// Whether completed background takes swap program and preview.
    #[must_use]
    pub fn flip_flop(&self) -> bool {
        self.flip_flop
    }
    /// Whether a manual or automatic take is active.
    #[must_use]
    pub fn is_in_flight(&self) -> bool {
        self.flight.is_some()
    }
    /// The active AUTO's anchor tick and duration, if an AUTO is in flight.
    #[must_use]
    pub fn auto_window(&self) -> Option<(i128, FrameCount)> {
        match self.flight {
            Some(Flight::Auto { start, rate, .. }) => Some((start, rate)),
            _ => None,
        }
    }
    /// The window until the active AUTO's take swaps the buses: its anchor
    /// tick and frame count. For a stinger that is the end of the mix window
    /// (ADR-0112 §5), and `None` once the take has swapped (the clip tail).
    #[must_use]
    pub fn take_window(&self) -> Option<(i128, u32)> {
        match self.flight {
            Some(Flight::Auto {
                start,
                rate,
                swapped,
                ..
            }) => match self.active_transition().stinger_timing() {
                Some(_) if swapped => None,
                Some(timing) => Some((start, timing.swap_at())),
                None => Some((start, rate.get())),
            },
            _ => None,
        }
    }

    /// The active stinger AUTO (ADR-0112 §5): its anchor tick, timing, player
    /// and whether the take has already swapped the buses. Allocation-free.
    #[must_use]
    pub fn stinger_flight(&self) -> Option<(i128, StingerTiming, &SourceRef, bool)> {
        let Some(Flight::Auto { start, swapped, .. }) = self.flight else {
            return None;
        };
        match self.active_transition() {
            descriptor @ TransitionDescriptor::Stinger { player, .. } => descriptor
                .stinger_timing()
                .map(|timing| (start, timing, player, swapped)),
            _ => None,
        }
    }

    /// Total completed takes, useful to correlate completion edges.
    #[must_use]
    pub fn completion_count(&self) -> u64 {
        self.completion_count
    }

    /// Set the number of upstream keys (at most [`MAX_KEYS`]); new keys start
    /// off. The keyer runtime owns key state (K3): the driver calls this
    /// when the defined USKs change, never per tick.
    ///
    /// # Errors
    /// [`SwitcherError::InFlight`] during an active take.
    pub fn set_key_count(&mut self, count: usize) -> Result<(), SwitcherError> {
        if self.flight.is_some() {
            return Err(SwitcherError::InFlight);
        }
        let count = count.min(MAX_KEYS);
        for key in self.keys_on_air.iter_mut().skip(count) {
            *key = false;
        }
        self.key_count = count;
        Ok(())
    }

    /// Mirror key `index` (1-based) to `on`, as the keyer runtime decided it
    /// (a loss policy or a key cut can differ from the machine's toggle).
    /// No allocation; out of range is ignored.
    pub fn set_key_on_air(&mut self, index: u32, on: bool) {
        if let Some(key) = index
            .checked_sub(1)
            .and_then(|i| usize::try_from(i).ok())
            .filter(|&i| i < self.key_count)
            .and_then(|i| self.keys_on_air.get_mut(i))
        {
            *key = on;
        }
    }

    /// Set per-M/E flip-flop behavior for subsequent completed takes.
    pub fn set_flip_flop(&mut self, enabled: bool) {
        self.flip_flop = enabled;
    }

    /// Stage the preview scene for the next take.
    ///
    /// # Errors
    /// Returns [`SwitcherError::InFlight`] during an active take.
    pub fn set_preview(&mut self, scene: SourceRef) -> Result<(), SwitcherError> {
        if self.flight.is_some() {
            return Err(SwitcherError::InFlight);
        }
        self.preview = scene;
        Ok(())
    }

    /// Select the elements that move on the next take. No duplicates or zero keys.
    ///
    /// # Errors
    /// Returns [`SwitcherError::NothingArmed`] for an empty set or
    /// [`SwitcherError::InvalidKey`] for duplicate/out-of-range indices, or
    /// [`SwitcherError::InFlight`] during an active take.
    pub fn arm(&mut self, armed: ArmedSet) -> Result<(), SwitcherError> {
        self.arm_shared(Arc::new(armed))
    }

    /// [`Self::arm`] with a set built off the clock (the `arm` verb carries
    /// it as an `Arc`, so the tick only moves it in). Validation is a fixed
    /// array scan; nothing is allocated.
    ///
    /// # Errors
    /// As [`Self::arm`].
    pub fn arm_shared(&mut self, armed: Arc<ArmedSet>) -> Result<(), SwitcherError> {
        if self.flight.is_some() {
            return Err(SwitcherError::InFlight);
        }
        if armed.is_empty() {
            return Err(SwitcherError::NothingArmed);
        }
        let mut seen = [false; MAX_KEYS];
        let seen = seen.get_mut(..self.key_count).unwrap_or(&mut []);
        for &index in &armed.keys {
            let Some(slot) = index
                .checked_sub(1)
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| seen.get_mut(i))
            else {
                return Err(SwitcherError::InvalidKey);
            };
            if *slot {
                return Err(SwitcherError::InvalidKey);
            }
            *slot = true;
        }
        self.armed = armed;
        Ok(())
    }

    /// Configure the next take; invalid dip/stinger parameters are rejected.
    ///
    /// # Errors
    /// Returns [`SwitcherError::InvalidTransition`] on invalid timing or
    /// [`SwitcherError::InFlight`] during an active take.
    pub fn set_transition(
        &mut self,
        descriptor: TransitionDescriptor,
    ) -> Result<(), SwitcherError> {
        if self.flight.is_some() {
            return Err(SwitcherError::InFlight);
        }
        let valid = descriptor.is_valid();
        if !valid {
            return Err(SwitcherError::InvalidTransition);
        }
        self.transition = descriptor;
        Ok(())
    }

    /// Start AUTO on this tick, or resume a manual take from its current position.
    /// Repeated AUTO during an automatic flight cannot stack.
    ///
    /// # Errors
    /// Returns [`SwitcherError::NothingArmed`] if no elements are armed.
    pub fn auto(&mut self, tick: Tick) -> Result<SwitcherProjection, SwitcherError> {
        self.require_armed()?;
        match self.flight {
            // Ignored repeat AUTO is invisible: report exactly sample(tick).
            Some(Flight::Auto { .. }) => return Ok(self.sample(tick)),
            Some(Flight::Manual { position }) => {
                let rate = self.rate();
                // ADR-T015 §3: round half up against the full u16 fixed-point scale.
                let elapsed = (u64::from(position) * u64::from(rate.get())
                    + u64::from(u16::MAX) / 2)
                    / u64::from(u16::MAX);
                self.flight = Some(Flight::Auto {
                    start: i128::from(tick.index) - i128::from(elapsed),
                    rate,
                    // Rounding to frames can land below the manual position. Guard
                    // reported progress until the tick-derived ramp catches up;
                    // the anchor and completion tick still follow ADR-T015 §3.
                    min_progress: Some(Progress::new(
                        u32::from(position),
                        FrameCount::try_from(u32::from(u16::MAX)).unwrap_or(FrameCount::ONE),
                    )),
                    swapped: false,
                });
                return Ok(self.sample(tick));
            }
            None => {}
        }
        if matches!(self.active_transition(), TransitionDescriptor::Cut) {
            return self.cut();
        }
        let rate = self.rate();
        self.flight = Some(Flight::Auto {
            start: i128::from(tick.index),
            rate,
            min_progress: None,
            swapped: false,
        });
        Ok(SwitcherProjection {
            progress: Progress::ZERO,
            started: true,
            completed: false,
        })
    }

    /// Start an idle AUTO that renders `descriptor` (typically
    /// [`Self::transition_with_rate`]) without changing the selection: the
    /// flight carries its own descriptor, cleared when the take ends.
    ///
    /// # Errors
    /// [`SwitcherError::InFlight`] during an active take,
    /// [`SwitcherError::InvalidTransition`] for an inadmissible descriptor,
    /// or [`SwitcherError::NothingArmed`].
    pub fn auto_with(
        &mut self,
        descriptor: TransitionDescriptor,
        tick: Tick,
    ) -> Result<SwitcherProjection, SwitcherError> {
        if self.flight.is_some() {
            return Err(SwitcherError::InFlight);
        }
        if !descriptor.is_valid() {
            return Err(SwitcherError::InvalidTransition);
        }
        self.require_armed()?;
        self.flight_transition = Some(descriptor);
        let projection = self.auto(tick);
        if self.flight.is_none() {
            // Completed at once (a cut) or refused: nothing is in flight.
            self.flight_transition = None;
        }
        projection
    }

    /// Set the absolute u16 T-bar position; duplicates do not advance progress.
    /// Manual input overrides any AUTO ramp; an in-sync zero cancels the flight.
    /// After a take ends above zero, lever input is inert until zero re-arms it.
    ///
    /// # Errors
    /// Returns [`SwitcherError::NothingArmed`] if no elements are armed.
    pub fn tbar(&mut self, position: u16, tick: Tick) -> Result<SwitcherProjection, SwitcherError> {
        self.require_armed()?;
        self.end_stinger_tail();
        // ADR-0055 §5: the absolute setter is idempotent; a re-sent identical
        // value never changes state (panels re-send at ~30 Hz). A nonzero
        // write during AUTO is not a duplicate of the manual state: it takes
        // ownership latest-wins (§5) even if it matches the historical value
        // AUTO resumed from. A parked lever is still ignored below.
        if position == self.last_manual_position
            && !matches!(self.flight, Some(Flight::Manual { .. }))
            && (position == 0
                || (!self.lever_out_of_sync && !matches!(self.flight, Some(Flight::Auto { .. }))))
        {
            return Ok(self.sample(tick));
        }
        if position == 0 {
            let parked = self.lever_out_of_sync;
            self.last_manual_position = 0;
            self.lever_out_of_sync = false;
            return Ok(if parked {
                self.sample(tick)
            } else {
                self.abort()
            });
        }
        if self.lever_out_of_sync {
            // Ignored inputs are invisible: any input the machine ignores must
            // return exactly what sample(tick) would have returned at this
            // tick, so an independent AUTO keeps its progress and completion.
            return Ok(self.sample(tick));
        }
        self.last_manual_position = position;
        let started = self.flight.is_none();
        if position == u16::MAX {
            let mut projection = self.finish();
            projection.started = started;
            return Ok(projection);
        }
        self.flight = Some(Flight::Manual { position });
        Ok(SwitcherProjection {
            progress: Progress::new(
                u32::from(position),
                FrameCount::try_from(u32::from(u16::MAX)).unwrap_or(FrameCount::ONE),
            ),
            started,
            completed: false,
        })
    }

    /// Instant take: complete the active flight or start and finish one cut.
    ///
    /// # Errors
    /// Returns [`SwitcherError::NothingArmed`] if no elements are armed.
    pub fn cut(&mut self) -> Result<SwitcherProjection, SwitcherError> {
        self.require_armed()?;
        // A stinger whose take already swapped is only drawing its clip: a
        // CUT is then a new take, not a second completion of the old one.
        self.end_stinger_tail();
        let started = self.flight.is_none();
        let mut projection = self.finish();
        projection.started = started;
        Ok(projection)
    }

    /// Cancel the active flight, keeping PGM/PVW, key states and arming intact.
    pub fn abort(&mut self) -> SwitcherProjection {
        self.flight = None;
        self.flight_transition = None;
        self.lever_out_of_sync = self.last_manual_position != 0;
        SwitcherProjection::idle()
    }

    /// Punch a scene directly onto program without a preview swap or key change.
    pub fn punch(&mut self, scene: SourceRef) -> SwitcherProjection {
        self.flight = None;
        self.flight_transition = None;
        self.lever_out_of_sync = self.last_manual_position != 0;
        self.program = scene;
        self.completion_count = self.completion_count.saturating_add(1);
        SwitcherProjection {
            progress: Progress::COMPLETE,
            started: true,
            completed: true,
        }
    }

    /// Project the current flight onto `tick`, completing at the terminal tick.
    pub fn sample(&mut self, tick: Tick) -> SwitcherProjection {
        match self.flight {
            None => SwitcherProjection::idle(),
            Some(Flight::Manual { position }) => SwitcherProjection {
                progress: Progress::new(
                    u32::from(position),
                    FrameCount::try_from(u32::from(u16::MAX)).unwrap_or(FrameCount::ONE),
                ),
                started: false,
                completed: false,
            },
            Some(Flight::Auto {
                start,
                rate,
                min_progress,
                swapped,
            }) => {
                let elapsed = (i128::from(tick.index) - start).max(0);
                if let Some(timing) = self.active_transition().stinger_timing() {
                    return self.sample_stinger(start, rate, swapped, timing, elapsed);
                }
                if elapsed >= i128::from(rate.get()) {
                    self.finish()
                } else {
                    let progress =
                        Progress::new(u32::try_from(elapsed).unwrap_or(rate.get()), rate);
                    let progress = match min_progress {
                        Some(floor) if progress < floor => floor,
                        Some(_) => {
                            self.flight = Some(Flight::Auto {
                                start,
                                rate,
                                min_progress: None,
                                swapped,
                            });
                            progress
                        }
                        None => progress,
                    };
                    SwitcherProjection {
                        progress,
                        started: false,
                        completed: false,
                    }
                }
            }
        }
    }

    /// A stinger flight at `elapsed` (ADR-0112 §5): the take swaps the buses
    /// at the end of the mix window (`completed` once), the flight then runs
    /// on through the clip tail and ends at `pre_roll + clip_duration`. A
    /// skipped tick past both swaps and ends in one projection.
    fn sample_stinger(
        &mut self,
        start: i128,
        rate: FrameCount,
        swapped: bool,
        timing: StingerTiming,
        elapsed: i128,
    ) -> SwitcherProjection {
        let total = i128::from(timing.total());
        if !swapped && elapsed >= i128::from(timing.swap_at()) {
            if elapsed >= total {
                return self.finish();
            }
            self.swap_buses();
            self.flight = Some(Flight::Auto {
                start,
                rate,
                min_progress: None,
                swapped: true,
            });
            return SwitcherProjection {
                progress: Progress::COMPLETE,
                started: false,
                completed: true,
            };
        }
        if swapped && elapsed >= total {
            // The clip tail ended: the take completed at the swap already.
            self.flight = None;
            self.flight_transition = None;
            self.lever_out_of_sync = self.last_manual_position != 0;
            return SwitcherProjection::idle();
        }
        let progress = if swapped {
            Progress::COMPLETE
        } else {
            Progress::new(
                u32::try_from(elapsed).unwrap_or(timing.swap_at()),
                FrameCount::try_from(timing.swap_at()).unwrap_or(FrameCount::ONE),
            )
        };
        SwitcherProjection {
            progress,
            started: false,
            completed: false,
        }
    }

    /// End a stinger flight that is in its clip tail (the take already
    /// swapped the buses, ADR-0112 §5), leaving the buses as they are.
    fn end_stinger_tail(&mut self) {
        if matches!(self.flight, Some(Flight::Auto { swapped: true, .. })) {
            self.flight = None;
            self.flight_transition = None;
            // As every other take end (ADR-0055 §5-6): a lever left off the
            // bottom stays parked until it returns to zero.
            self.lever_out_of_sync = self.last_manual_position != 0;
        }
    }

    fn require_armed(&self) -> Result<(), SwitcherError> {
        if self.armed.is_empty() {
            Err(SwitcherError::NothingArmed)
        } else {
            Ok(())
        }
    }

    /// The selected descriptor with its duration replaced by `rate`: an AUTO
    /// carries its own rate and keeps the selected kind (ADR-0112 §3). A
    /// CUT selection becomes a MIX, as an AUTO always has a duration. A
    /// stinger keeps its own timing (pre-roll plus clip, ADR-0112 §5) and is
    /// returned unchanged.
    #[must_use]
    pub fn transition_with_rate(&self, rate: FrameCount) -> TransitionDescriptor {
        let mut next = self.transition.clone();
        match &mut next {
            TransitionDescriptor::Mix { rate: r }
            | TransitionDescriptor::Dip { rate: r, .. }
            | TransitionDescriptor::Wipe { rate: r, .. }
            | TransitionDescriptor::DvePush { rate: r, .. }
            | TransitionDescriptor::DveSqueeze { rate: r, .. } => *r = rate,
            TransitionDescriptor::Cut => next = TransitionDescriptor::Mix { rate },
            _ => {}
        }
        next
    }

    fn rate(&self) -> FrameCount {
        match self.active_transition() {
            TransitionDescriptor::Mix { rate }
            | TransitionDescriptor::Dip { rate, .. }
            | TransitionDescriptor::Wipe { rate, .. }
            | TransitionDescriptor::DvePush { rate, .. }
            | TransitionDescriptor::DveSqueeze { rate, .. } => *rate,
            descriptor @ TransitionDescriptor::Stinger { .. } => descriptor
                .stinger_timing()
                .and_then(|timing| FrameCount::try_from(timing.total()).ok())
                .unwrap_or(FrameCount::ONE),
            _ => FrameCount::ONE,
        }
    }

    fn finish(&mut self) -> SwitcherProjection {
        self.flight = None;
        self.flight_transition = None;
        self.lever_out_of_sync = self.last_manual_position != 0;
        self.swap_buses();
        SwitcherProjection {
            progress: Progress::COMPLETE,
            started: false,
            completed: true,
        }
    }

    /// Complete the take: swap the armed background and toggle armed keys.
    fn swap_buses(&mut self) {
        if self.armed.background {
            if self.flip_flop {
                std::mem::swap(&mut self.program, &mut self.preview);
            } else {
                self.program = self.preview.clone();
            }
        }
        for &index in &self.armed.keys {
            if let Some(key) = index
                .checked_sub(1)
                .and_then(|i| usize::try_from(i).ok())
                .filter(|&i| i < self.key_count)
                .and_then(|i| self.keys_on_air.get_mut(i))
            {
                *key = !*key;
            }
        }
        self.completion_count = self.completion_count.saturating_add(1);
    }
}
